use std::env::consts::{ARCH, OS};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use flate2::{write::GzEncoder, Compression};
use nshvm::config::Config;
use nshvm::net::{HttpClient, NetworkConfig};
use nshvm::paths::Paths;
use nshvm::release::{asset_name_for, sha256_file};
use tempfile::TempDir;

struct NetFixture {
    _tmp: TempDir,
    data: PathBuf,
    config: PathBuf,
    work: PathBuf,
    bin_dir: PathBuf,
}

impl NetFixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path();
        let work = p.join("work");
        let bin_dir = p.join("bin");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        Self {
            data: p.join("data"),
            config: p.join("config"),
            work,
            bin_dir,
            _tmp: tmp,
        }
    }

    fn cmd(&self, args: &[&str], releases_base: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nshvm"));
        cmd.args(args)
            .current_dir(&self.work)
            .env("NSHVM_DATA_DIR", &self.data)
            .env("NSHVM_CONFIG_DIR", &self.config)
            .env("NSHVM_RELEASES_BASE", releases_base)
            .env_remove("NSH_VERSION")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("NSHVM_NO_GH_AUTH")
            .env_remove("NSHVM_GH_BIN")
            .env_remove("NSHVM_GH_TIMEOUT_MS");
        cmd
    }

    #[cfg(unix)]
    fn write_fake_gh(&self, name: &str, script_body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.bin_dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{script_body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().to_string()
}

fn build_fake_archive(ver: &str) -> (String, Vec<u8>, String) {
    let tmp = TempDir::new().unwrap();
    let asset = asset_name_for(OS, ARCH).unwrap();
    let archive = tmp.path().join(&asset);
    if asset.ends_with(".tar.gz") {
        let gz = GzEncoder::new(File::create(&archive).unwrap(), Compression::default());
        let mut tar = tar::Builder::new(gz);
        let body = format!("#!/bin/sh\necho nsh {ver}\n");
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(body.len() as u64);
        hdr.set_mode(0o755);
        hdr.set_cksum();
        tar.append_data(&mut hdr, "nsh", body.as_bytes()).unwrap();
        tar.into_inner().unwrap().finish().unwrap();
    } else {
        let mut z = zip::ZipWriter::new(File::create(&archive).unwrap());
        z.start_file("nsh.exe", zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(format!("fake {ver}").as_bytes()).unwrap();
        z.finish().unwrap();
    }
    let sha = sha256_file(&archive).unwrap();
    let bytes = fs::read(&archive).unwrap();
    (asset, bytes, sha)
}

fn write_local_release(base: &Path, ver: &str, bad_sha: bool) {
    let dl = base.join("download").join(format!("v{ver}"));
    fs::create_dir_all(&dl).unwrap();
    let (asset, bytes, actual) = build_fake_archive(ver);
    fs::write(dl.join(&asset), bytes).unwrap();
    let expected = if bad_sha { "0".repeat(64) } else { actual };
    fs::write(
        dl.join(format!("{asset}.sha256")),
        format!("{expected}  {asset}\n"),
    )
    .unwrap();
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    path: String,
    auth: Option<String>,
}

fn read_http_request(stream: &TcpStream) -> RecordedRequest {
    let mut reader = BufReader::new(stream);
    let mut first_line = String::new();
    let _ = reader.read_line(&mut first_line);
    let path = first_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();

    let mut auth = None;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    if k.eq_ignore_ascii_case("authorization") {
                        auth = Some(v.trim().to_string());
                    }
                }
            }
        }
    }
    RecordedRequest { path, auth }
}

fn shutdown_server(addr: &str, handle: thread::JoinHandle<()>) {
    if let Ok(mut s) = TcpStream::connect(addr) {
        let _ = s.write_all(b"GET /__shutdown HTTP/1.1\r\nHost: localhost\r\n\r\n");
    }
    handle.join().unwrap();
}

/// Spawns a mock server that enforces rate limit on anonymous requests (or all requests when
/// `accept_token` is `None`), returning `rate_limit_status` (403 or 429) with `x-ratelimit-remaining: 0`
/// and `x-ratelimit-reset`.
fn spawn_auth_mock_server(
    accept_token: Option<String>,
    rate_limit_status: u16,
    reset_ts: u64,
) -> (
    String,
    Arc<Mutex<Vec<RecordedRequest>>>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let rec = Arc::clone(&recorded);

    let handle = thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let req = read_http_request(&stream);
            if req.path == "/__shutdown" {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                break;
            }
            rec.lock().unwrap().push(req.clone());

            let expected_auth = accept_token.as_ref().map(|t| format!("Bearer {t}"));
            let authorized = match (&expected_auth, &req.auth) {
                (Some(exp), Some(got)) => exp == got,
                _ => false,
            };

            if authorized {
                let body = r#"[{"tag_name":"v0.9.0"},{"tag_name":"v0.8.0"}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let body = r#"{"message":"API rate limit exceeded for 127.0.0.1."}"#;
                let reason = if rate_limit_status == 429 {
                    "Too Many Requests"
                } else {
                    "Forbidden"
                };
                let resp = format!(
                    "HTTP/1.1 {rate_limit_status} {reason}\r\n\
                     Content-Type: application/json\r\n\
                     x-ratelimit-remaining: 0\r\n\
                     x-ratelimit-reset: {reset_ts}\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            let _ = stream.flush();
        }
    });

    (addr.to_string(), recorded, handle)
}

#[test]
fn config_parse_and_proxy_resolution_rules() {
    let cfg = Config::parse(
        r#"
        # comment line
        token = "ghp_config_token_123" # trailing comment
        proxy = 'http://127.0.0.1:7890'
        unknown_key = ignored
        "#,
    )
    .unwrap();
    assert_eq!(cfg.token.as_deref(), Some("ghp_config_token_123"));
    assert_eq!(cfg.proxy.as_deref(), Some("http://127.0.0.1:7890"));

    // Proxy selection & NO_PROXY rules
    let net = NetworkConfig {
        proxy: None,
        env_http_proxy: Some("http://http-proxy:8080".into()),
        env_https_proxy: Some("http://https-proxy:8443".into()),
        env_all_proxy: Some("http://all-proxy:1080".into()),
        env_no_proxy: Some("localhost, 127.0.0.1, .internal.example.com, bypass.org:9000".into()),
        ..Default::default()
    };

    assert_eq!(
        net.proxy_for_url("https://api.github.com/repos/longbridge/nsh/releases"),
        Some("http://https-proxy:8443")
    );
    assert_eq!(
        net.proxy_for_url("http://example.com/releases.json"),
        Some("http://http-proxy:8080")
    );
    assert_eq!(
        net.proxy_for_url("http://localhost:8080/releases.json"),
        None
    );
    assert_eq!(net.proxy_for_url("http://127.0.0.1:12345/test"), None);
    assert_eq!(
        net.proxy_for_url("https://api.internal.example.com/v1"),
        None
    );
    assert_eq!(
        net.proxy_for_url("https://notinternal.example.com/v1"),
        Some("http://https-proxy:8443")
    );
    assert_eq!(net.proxy_for_url("http://bypass.org:9000/a"), None);
    assert_eq!(
        net.proxy_for_url("http://bypass.org:8080/a"),
        Some("http://http-proxy:8080")
    );

    // Explicit proxy overrides env & NO_PROXY
    let explicit = NetworkConfig {
        proxy: Some("http://custom-proxy:9999".into()),
        ..net
    };
    assert_eq!(
        explicit.proxy_for_url("http://127.0.0.1:12345/test"),
        Some("http://custom-proxy:9999")
    );

    // Debug output must never leak tokens
    let secret = "ghp_super_secret_never_leak_987654";
    let with_tok = NetworkConfig {
        token: Some(secret.into()),
        ..Default::default()
    };
    let dbg_cfg = format!("{with_tok:?}");
    assert!(!dbg_cfg.contains(secret));
    let client = HttpClient::new(with_tok);
    let dbg_client = format!("{client:?}");
    assert!(!dbg_client.contains(secret));
}

#[test]
fn explicit_token_priority_cli_env_config() {
    let f = NetFixture::new();
    fs::create_dir_all(&f.config).unwrap();
    fs::write(f.config.join("config.toml"), "token = \"cfg_tok_111\"\n").unwrap();

    // 1. CLI --token wins over GITHUB_TOKEN, GH_TOKEN, and config.toml
    let (addr, recorded, handle) =
        spawn_auth_mock_server(Some("cli_tok_999".into()), 403, 1_999_999_999);
    let out = f
        .cmd(
            &["--token", "cli_tok_999", "list-remote"],
            &format!("http://{addr}"),
        )
        .env("GITHUB_TOKEN", "env_github_tok")
        .env("GH_TOKEN", "env_gh_tok")
        .output()
        .unwrap();
    shutdown_server(&addr, handle);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "v0.9.0\nv0.8.0");
    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].auth.as_deref(), Some("Bearer cli_tok_999"));

    // 2. GITHUB_TOKEN wins over GH_TOKEN and config.toml
    let (addr, recorded, handle) =
        spawn_auth_mock_server(Some("env_github_tok".into()), 403, 1_999_999_999);
    let out = f
        .cmd(&["list-remote"], &format!("http://{addr}"))
        .env("GITHUB_TOKEN", "env_github_tok")
        .env("GH_TOKEN", "env_gh_tok")
        .output()
        .unwrap();
    shutdown_server(&addr, handle);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert_eq!(
        recorded.lock().unwrap()[0].auth.as_deref(),
        Some("Bearer env_github_tok")
    );

    // 3. GH_TOKEN wins over config.toml
    let (addr, recorded, handle) =
        spawn_auth_mock_server(Some("env_gh_tok".into()), 403, 1_999_999_999);
    let out = f
        .cmd(&["list-remote"], &format!("http://{addr}"))
        .env("GH_TOKEN", "env_gh_tok")
        .output()
        .unwrap();
    shutdown_server(&addr, handle);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert_eq!(
        recorded.lock().unwrap()[0].auth.as_deref(),
        Some("Bearer env_gh_tok")
    );

    // 4. config.toml token used when CLI & env absent
    let (addr, recorded, handle) =
        spawn_auth_mock_server(Some("cfg_tok_111".into()), 403, 1_999_999_999);
    let out = f
        .cmd(&["list-remote"], &format!("http://{addr}"))
        .output()
        .unwrap();
    shutdown_server(&addr, handle);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert_eq!(
        recorded.lock().unwrap()[0].auth.as_deref(),
        Some("Bearer cfg_tok_111")
    );
}

#[cfg(unix)]
#[test]
fn anonymous_rate_limit_triggers_gh_fallback_once_and_never_leaks_token() {
    let f = NetFixture::new();
    let secret_token = "gho_fake_discovered_token_xyz789";
    let fake_gh = f.write_fake_gh(
        "fake-gh",
        &format!(
            r#"if [ "$1" = "auth" ] && [ "$2" = "token" ]; then echo "{secret_token}"; exit 0; fi; exit 1"#
        ),
    );

    // Test both 403 and 429 rate limit responses
    for status in [403u16, 429u16] {
        let (addr, recorded, handle) =
            spawn_auth_mock_server(Some(secret_token.into()), status, 1_999_999_999);
        let out = f
            .cmd(&["list-remote"], &format!("http://{addr}"))
            .env("NSHVM_GH_BIN", &fake_gh)
            .output()
            .unwrap();
        shutdown_server(&addr, handle);

        assert!(
            out.status.success(),
            "status {status}: stderr={}",
            text(&out.stderr)
        );
        assert_eq!(text(&out.stdout), "v0.9.0\nv0.8.0");

        let stderr = text(&out.stderr);
        assert!(
            stderr.contains("gh auth token"),
            "expected stderr note about gh fallback, got: {stderr}"
        );
        assert!(
            !stderr.contains(secret_token),
            "token leaked in stderr: {stderr}"
        );
        assert!(
            !text(&out.stdout).contains(secret_token),
            "token leaked in stdout"
        );

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2, "expected initial anonymous + 1 retry");
        assert_eq!(reqs[0].auth, None);
        assert_eq!(
            reqs[1].auth.as_deref(),
            Some("Bearer gho_fake_discovered_token_xyz789")
        );
    }

    // If retry ALSO gets rate-limited, retry at most once (2 total requests) and never leak token
    let (addr, recorded, handle) = spawn_auth_mock_server(None, 403, 1_999_999_999);
    let out = f
        .cmd(&["list-remote"], &format!("http://{addr}"))
        .env("NSHVM_GH_BIN", &fake_gh)
        .output()
        .unwrap();
    shutdown_server(&addr, handle);
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(
        !stderr.contains(secret_token),
        "token leaked on retry failure"
    );
    assert!(
        stderr.contains("1999999999"),
        "expected reset timestamp in error: {stderr}"
    );
    assert_eq!(recorded.lock().unwrap().len(), 2, "must retry at most once");
}

#[cfg(unix)]
#[test]
fn rate_limit_fallback_disabled_or_missing_gh_degrades_gracefully_with_reset_time() {
    let f = NetFixture::new();
    let reset_ts = 1_987_654_321u64;

    // Case 1: NSHVM_NO_GH_AUTH=1 disables gh even when valid gh exists
    let marker = f.work.join("gh_was_called");
    let fake_gh = f.write_fake_gh(
        "fake-gh-marker",
        &format!(r#"touch "{}"; echo "should_not_use""#, marker.display()),
    );
    let (addr, recorded, handle) =
        spawn_auth_mock_server(Some("should_not_use".into()), 403, reset_ts);
    let out = f
        .cmd(&["list-remote"], &format!("http://{addr}"))
        .env("NSHVM_GH_BIN", &fake_gh)
        .env("NSHVM_NO_GH_AUTH", "1")
        .output()
        .unwrap();
    shutdown_server(&addr, handle);
    assert!(!out.status.success());
    assert!(
        !marker.exists(),
        "gh should not be invoked when NSHVM_NO_GH_AUTH=1"
    );
    assert_eq!(recorded.lock().unwrap().len(), 1);
    let stderr = text(&out.stderr);
    assert!(stderr.contains(&reset_ts.to_string()), "stderr: {stderr}");

    // Case 2: missing gh binary silently degrades and reports reset time
    let (addr, recorded, handle) = spawn_auth_mock_server(None, 429, reset_ts);
    let out = f
        .cmd(&["list-remote"], &format!("http://{addr}"))
        .env("NSHVM_GH_BIN", "/nonexistent/path/to/gh")
        .output()
        .unwrap();
    shutdown_server(&addr, handle);
    assert!(!out.status.success());
    assert_eq!(recorded.lock().unwrap().len(), 1);
    let stderr = text(&out.stderr);
    assert!(stderr.contains(&reset_ts.to_string()), "stderr: {stderr}");
    assert!(
        !stderr.contains("No such file"),
        "should degrade silently: {stderr}"
    );

    // Case 3: hanging gh binary times out cleanly
    let slow_gh = f.write_fake_gh("slow-gh", "sleep 5; echo late_token");
    let (addr, recorded, handle) = spawn_auth_mock_server(Some("late_token".into()), 403, reset_ts);
    let out = f
        .cmd(&["list-remote"], &format!("http://{addr}"))
        .env("NSHVM_GH_BIN", &slow_gh)
        .env("NSHVM_GH_TIMEOUT_MS", "150")
        .output()
        .unwrap();
    shutdown_server(&addr, handle);
    assert!(!out.status.success());
    assert_eq!(recorded.lock().unwrap().len(), 1);
    assert!(text(&out.stderr).contains(&reset_ts.to_string()));
}

/// Spawns a local HTTP release server serving `/releases.json`, `/download/v<ver>/<asset>`,
/// and `/download/v<ver>/<asset>.sha256` with `Content-Length`.
fn spawn_release_http_server(versions: Vec<(&str, bool)>) -> (String, thread::JoinHandle<()>) {
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut json_entries = Vec::new();
    for (ver, bad_sha) in versions {
        let (asset, bytes, actual_sha) = build_fake_archive(ver);
        let sha = if bad_sha { "0".repeat(64) } else { actual_sha };
        files.push((format!("/download/v{ver}/{asset}"), bytes));
        files.push((
            format!("/download/v{ver}/{asset}.sha256"),
            format!("{sha}  {asset}\n").into_bytes(),
        ));
        json_entries.push(format!(r#"{{"tag_name":"v{ver}"}}"#));
    }
    files.push((
        "/releases.json".to_string(),
        format!("[{}]", json_entries.join(",")).into_bytes(),
    ));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let files = Arc::new(files);

    let handle = thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let req = read_http_request(&stream);
            if req.path == "/__shutdown" {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                break;
            }
            let files = Arc::clone(&files);
            thread::spawn(move || {
                if let Some((_, body)) = files.iter().find(|(p, _)| p == &req.path) {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(body);
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
                let _ = stream.flush();
            });
        }
    });

    (addr.to_string(), handle)
}

/// Spawns a local HTTP proxy supporting both `CONNECT` tunnels and standard HTTP proxy requests,
/// counting how many requests were routed through it.
fn spawn_connect_proxy() -> (String, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let proxied = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&proxied);

    let handle = thread::spawn(move || {
        for stream in listener.incoming() {
            let mut client = stream.unwrap();
            let mut reader = BufReader::new(client.try_clone().unwrap());
            let mut first_line = String::new();
            let _ = reader.read_line(&mut first_line);
            let mut parts = first_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let target = parts.next().unwrap_or("").to_string();

            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if line == "\r\n" || line == "\n" => break,
                    Ok(_) => headers.push(line),
                }
            }

            if target == "/__shutdown" {
                let _ = client.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                break;
            }

            if method == "CONNECT" {
                count.fetch_add(1, Ordering::SeqCst);
                let mut upstream = TcpStream::connect(&target).unwrap();
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .unwrap();
                client.flush().unwrap();

                let mut c_read = client.try_clone().unwrap();
                let mut u_write = upstream.try_clone().unwrap();
                thread::spawn(move || {
                    let _ = io::copy(&mut c_read, &mut u_write);
                });
                thread::spawn(move || {
                    let _ = io::copy(&mut upstream, &mut client);
                });
            } else if let Some(rest) = target.strip_prefix("http://") {
                count.fetch_add(1, Ordering::SeqCst);
                let (hostport, path) = match rest.find('/') {
                    Some(idx) => (&rest[..idx], &rest[idx..]),
                    None => (rest, "/"),
                };
                let mut upstream = TcpStream::connect(hostport).unwrap();
                let mut fwd = format!("{method} {path} HTTP/1.1\r\n");
                for h in headers {
                    fwd.push_str(&h);
                }
                fwd.push_str("\r\n");
                upstream.write_all(fwd.as_bytes()).unwrap();
                upstream.flush().unwrap();
                let _ = io::copy(&mut upstream, &mut client);
                let _ = client.flush();
            }
        }
    });

    (addr.to_string(), proxied, handle)
}

#[test]
fn custom_proxy_routes_api_and_asset_downloads_via_cli_and_env() {
    let f = NetFixture::new();
    let (srv_addr, srv_handle) = spawn_release_http_server(vec![("0.9.0", false)]);
    let (proxy_addr, tunnels, proxy_handle) = spawn_connect_proxy();
    let base = format!("http://{srv_addr}");
    let proxy_url = format!("http://{proxy_addr}");

    // 1. CLI --proxy routes list-remote through proxy
    let out = f
        .cmd(&["--proxy", &proxy_url, "list-remote"], &base)
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "v0.9.0");
    assert!(
        tunnels.load(Ordering::SeqCst) >= 1,
        "expected list-remote to tunnel through proxy"
    );

    // 2. config.toml proxy routes list-remote through proxy
    fs::create_dir_all(&f.config).unwrap();
    fs::write(
        f.config.join("config.toml"),
        format!("proxy = \"{proxy_url}\"\n"),
    )
    .unwrap();
    let before_cfg = tunnels.load(Ordering::SeqCst);
    let out = f.cmd(&["list-remote"], &base).output().unwrap();
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "v0.9.0");
    assert!(
        tunnels.load(Ordering::SeqCst) > before_cfg,
        "expected config.toml proxy to route list-remote"
    );
    fs::remove_file(f.config.join("config.toml")).unwrap();

    // 3. HTTP_PROXY env var routes asset download (sha256 + archive) through proxy
    let before = tunnels.load(Ordering::SeqCst);
    let out = f
        .cmd(&["install", "0.9.0"], &base)
        .env("HTTP_PROXY", &proxy_url)
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(
        tunnels.load(Ordering::SeqCst) > before,
        "expected install asset download to tunnel through HTTP_PROXY"
    );
    assert!(f
        .data
        .join("versions/0.9.0")
        .join(Paths::bin_name())
        .is_file());

    shutdown_server(&proxy_addr, proxy_handle);
    shutdown_server(&srv_addr, srv_handle);
}

fn assert_clean_non_tty_output(out: &Output) {
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout_str.contains('\x1b') && !stdout_str.contains('\r'),
        "progress bar polluted stdout in non-TTY mode: {stdout_str:?}"
    );
}

#[test]
fn concurrent_multi_version_install_succeeds_cleanly_over_http_without_tty_pollution() {
    let f = NetFixture::new();
    let (srv_addr, srv_handle) =
        spawn_release_http_server(vec![("0.8.0", false), ("0.9.0", false), ("0.10.0", false)]);
    let base = format!("http://{srv_addr}");

    // Duplicate 0.8.0 / v0.8.0 tests deduplication; 3 distinct versions install concurrently
    let out = f
        .cmd(&["install", "0.8.0", "v0.8.0", "0.9.0", "0.10.0"], &base)
        .output()
        .unwrap();
    shutdown_server(&srv_addr, srv_handle);

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert_clean_non_tty_output(&out);
    assert!(
        text(&out.stderr).is_empty(),
        "expected silent progress bar in non-TTY mode, got stderr: {}",
        text(&out.stderr)
    );

    let stdout = text(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "expected 3 deduplicated install lines: {stdout}"
    );
    assert!(lines[0].contains("Installed nsh v0.8.0"));
    assert!(lines[1].contains("Installed nsh v0.9.0"));
    assert!(lines[2].contains("Installed nsh v0.10.0"));

    // Verify all installed binaries exist and no leftover .tmp-* directories remain
    for ver in ["0.8.0", "0.9.0", "0.10.0"] {
        let bin = f.data.join("versions").join(ver).join(Paths::bin_name());
        assert!(bin.is_file(), "missing installed binary for {ver}");
        #[cfg(unix)]
        {
            let run = Command::new(&bin).output().unwrap();
            assert!(run.status.success());
            assert_eq!(text(&run.stdout), format!("nsh {ver}"));
        }
    }
    let leftover_tmp: Vec<_> = fs::read_dir(f.data.join("versions"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
        .collect();
    assert!(
        leftover_tmp.is_empty(),
        "leftover temp dirs: {leftover_tmp:?}"
    );
}

#[test]
fn concurrent_multi_version_install_partial_failure_keeps_good_versions_and_reports_clearly() {
    let f = NetFixture::new();
    let local_releases = f.work.join("local_releases");
    write_local_release(&local_releases, "0.8.0", false);
    write_local_release(&local_releases, "0.9.0", true); // bad sha256
    write_local_release(&local_releases, "0.10.0", false);

    let out = f
        .cmd(
            &["install", "0.8.0", "0.9.0", "0.10.0"],
            local_releases.to_str().unwrap(),
        )
        .output()
        .unwrap();

    assert!(
        !out.status.success(),
        "expected non-zero exit on partial failure"
    );
    assert_clean_non_tty_output(&out);

    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("1 of 3 version(s) failed"),
        "expected summary count in stderr: {stderr}"
    );
    assert!(
        stderr.contains("Installed nsh v0.8.0") && stderr.contains("Installed nsh v0.10.0"),
        "expected succeeded versions in summary: {stderr}"
    );
    assert!(
        stderr.contains("Failed to install nsh v0.9.0") && stderr.contains("sha256 mismatch"),
        "expected failure reason for 0.9.0: {stderr}"
    );

    // Good versions installed, bad version rejected with no leftover temp dirs
    assert!(f
        .data
        .join("versions/0.8.0")
        .join(Paths::bin_name())
        .is_file());
    assert!(f
        .data
        .join("versions/0.10.0")
        .join(Paths::bin_name())
        .is_file());
    assert!(!f.data.join("versions/0.9.0").exists());
    let leftover_tmp: Vec<_> = fs::read_dir(f.data.join("versions"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
        .collect();
    assert!(
        leftover_tmp.is_empty(),
        "leftover temp dirs: {leftover_tmp:?}"
    );
}
