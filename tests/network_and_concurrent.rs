mod common;

use std::env::consts::{ARCH, OS};
use std::fs;
use std::io::{self, Cursor, Read};
#[cfg(unix)]
use std::process::Command;
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use common::{
    build_archive, spawn_release_server, text, Fixture, MockProxy, MockServer, MockSocks5Proxy,
};
use indicatif::{MultiProgress, ProgressDrawTarget, TermLike};
use nshvm::archive::AssetStream;
use nshvm::config::Config;
use nshvm::net::{HttpClient, NetworkConfig};
use nshvm::paths::Paths;
use nshvm::release::{ReleaseBackend, ReleaseInfo};
use nshvm::self_update;
use nshvm::version::Version;

fn spawn_auth_server(accept_token: Option<&str>, rl_status: u16, reset_ts: u64) -> MockServer {
    let expected = accept_token.map(|t| format!("Bearer {t}"));
    MockServer::spawn(move |req| {
        if expected.is_some() && req.auth == expected {
            (
                200,
                vec![],
                br#"[{"tag_name":"v0.9.0"},{"tag_name":"v0.8.0"}]"#.to_vec(),
            )
        } else {
            (
                rl_status,
                vec![
                    ("x-ratelimit-remaining".into(), "0".into()),
                    ("x-ratelimit-reset".into(), reset_ts.to_string()),
                ],
                br#"{"message":"API rate limit exceeded for 127.0.0.1."}"#.to_vec(),
            )
        }
    })
}

fn assert_clean_non_tty(out: &Output) {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stdout.contains('\x1b') && !stdout.contains('\r'),
        "progress bar polluted stdout: {stdout:?}"
    );
    assert!(
        !stderr.contains('\x1b') && !stderr.contains('\r'),
        "progress bar leaked ANSI/CR to non-TTY stderr: {stderr:?}"
    );
    for stage in [
        "Fetching checksum",
        "Downloading ",
        "Verifying SHA-256",
        "Extracting ",
        "Checking latest nshvm release",
        "Resolving latest nsh release",
        "Resolving LTS nsh release",
        "Searching remote nsh releases",
        "is not installed; installing",
    ] {
        assert!(
            !stdout.contains(stage),
            "stage log '{stage}' polluted stdout: {stdout:?}"
        );
    }
}

#[test]
fn config_toml_parse_proxy_rules_and_token_redaction() {
    let cfg = Config::parse(
        "# comment\ntoken = \"ghp_config_token_123\" # trailing\nproxy = 'http://127.0.0.1:7890'\nunknown_key = \"ignored\"\n",
    )
    .unwrap();
    assert_eq!(cfg.token.as_deref(), Some("ghp_config_token_123"));
    assert_eq!(cfg.proxy.as_deref(), Some("http://127.0.0.1:7890"));

    // Verify reqwest accepts HTTP, HTTPS, SOCKS4, SOCKS4A, SOCKS5, SOCKS5H, and authenticated proxy URLs
    for raw in [
        "http://127.0.0.1:7890",
        "http://user:pass@127.0.0.1:7890",
        "https://127.0.0.1:7890",
        "socks4://127.0.0.1:1080",
        "socks4a://127.0.0.1:1080",
        "socks5://127.0.0.1:7891",
        "socks5://user:pass@127.0.0.1:7891",
        "socks5h://127.0.0.1:7891",
    ] {
        assert!(
            reqwest::Proxy::all(raw).is_ok(),
            "expected reqwest::Proxy::all to accept {raw}"
        );
    }

    let secret = "ghp_super_secret_never_leak_987654";
    let with_tok = NetworkConfig {
        token: Some(secret.into()),
        ..Default::default()
    };
    assert!(!format!("{with_tok:?}").contains(secret));
    assert!(!format!("{:?}", HttpClient::new(with_tok)).contains(secret));
}

#[test]
fn explicit_token_priority_cli_env_config() {
    let f = Fixture::new();
    fs::create_dir_all(&f.config).unwrap();
    fs::write(f.config.join("config.toml"), "token = \"cfg_tok_111\"\n").unwrap();

    type Case<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)], &'a str);
    let cases: &[Case<'_>] = &[
        (
            &["--token", "cli_tok_999", "list-remote"],
            &[("GITHUB_TOKEN", "env_gh1"), ("GH_TOKEN", "env_gh2")],
            "cli_tok_999",
        ),
        (
            &["list-remote"],
            &[("GITHUB_TOKEN", "env_gh1"), ("GH_TOKEN", "env_gh2")],
            "env_gh1",
        ),
        (&["list-remote"], &[("GH_TOKEN", "env_gh2")], "env_gh2"),
        (&["list-remote"], &[], "cfg_tok_111"),
    ];
    for &(args, envs, expected) in cases {
        let srv = spawn_auth_server(Some(expected), 403, 1_999_999_999);
        let mut cmd = f.run_base(args, &srv.url());
        for &(k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success() && text(&out.stdout) == "v0.9.0\nv0.8.0");
        assert_eq!(
            srv.requests()[0].auth.as_deref(),
            Some(format!("Bearer {expected}").as_str())
        );
    }
}

#[cfg(unix)]
#[test]
fn anonymous_rate_limit_gh_fallback_and_graceful_degradation() {
    let f = Fixture::new();
    let secret = "gho_fake_discovered_token_xyz789";
    let fake_gh = f.write_fake_gh(
        "fake-gh",
        &format!(r#"if [ "$1" = "auth" ] && [ "$2" = "token" ]; then echo "{secret}"; exit 0; fi; exit 1"#),
    );

    for status in [403u16, 429u16] {
        let srv = spawn_auth_server(Some(secret), status, 1_999_999_999);
        let out = f
            .run_base(&["list-remote"], &srv.url())
            .env("NSHVM_GH_BIN", &fake_gh)
            .output()
            .unwrap();
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        assert!(
            out.status.success() && stdout == "v0.9.0\nv0.8.0" && stderr.contains("gh auth token")
        );
        assert!(!stderr.contains(secret) && !stdout.contains(secret));
        let reqs = srv.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].auth, None);
        assert_eq!(
            reqs[1].auth.as_deref(),
            Some(format!("Bearer {secret}").as_str())
        );
    }

    let srv = spawn_auth_server(None, 403, 1_999_999_999);
    let out = f
        .run_base(&["list-remote"], &srv.url())
        .env("NSHVM_GH_BIN", &fake_gh)
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert!(
        !out.status.success()
            && !stderr.contains(secret)
            && stderr.contains("1999999999")
            && srv.requests().len() == 2
    );

    let reset_ts = 1_987_654_321u64;
    let marker = f.work.join("gh_called");
    let marker_gh = f.write_fake_gh(
        "marker-gh",
        &format!(r#"touch "{}"; echo "tok""#, marker.display()),
    );
    let srv = spawn_auth_server(Some("tok"), 403, reset_ts);
    let out = f
        .run_base(&["list-remote"], &srv.url())
        .env("NSHVM_GH_BIN", &marker_gh)
        .env("NSHVM_NO_GH_AUTH", "1")
        .output()
        .unwrap();
    assert!(
        !out.status.success()
            && !marker.exists()
            && srv.requests().len() == 1
            && text(&out.stderr).contains(&reset_ts.to_string())
    );

    let srv = spawn_auth_server(None, 429, reset_ts);
    let out = f
        .run_base(&["list-remote"], &srv.url())
        .env("NSHVM_GH_BIN", "/nonexistent/gh")
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert!(
        !out.status.success()
            && stderr.contains(&reset_ts.to_string())
            && !stderr.contains("No such file")
    );

    let slow_gh = f.write_fake_gh("slow-gh", "sleep 5; echo late_token");
    let srv = spawn_auth_server(Some("late_token"), 403, reset_ts);
    let out = f
        .run_base(&["list-remote"], &srv.url())
        .env("NSHVM_GH_BIN", &slow_gh)
        .env("NSHVM_GH_TIMEOUT_MS", "150")
        .output()
        .unwrap();
    assert!(
        !out.status.success()
            && srv.requests().len() == 1
            && text(&out.stderr).contains(&reset_ts.to_string())
    );
}

#[test]
fn custom_proxy_routes_api_downloads_and_self_update_reuses_http_client() {
    let f = Fixture::new();
    let srv = spawn_release_server("nsh", &[("0.9.0", false)]);
    let proxy = MockProxy::spawn();

    let out = f
        .run_base(&["--proxy", &proxy.url(), "list-remote"], &srv.url())
        .output()
        .unwrap();
    assert!(out.status.success() && text(&out.stdout) == "v0.9.0" && proxy.hits() >= 1);

    fs::create_dir_all(&f.config).unwrap();
    fs::write(
        f.config.join("config.toml"),
        format!("proxy = \"{}\"\n", proxy.url()),
    )
    .unwrap();
    let before = proxy.hits();
    assert!(
        f.run_base(&["list-remote"], &srv.url())
            .output()
            .unwrap()
            .status
            .success()
            && proxy.hits() > before
    );
    fs::remove_file(f.config.join("config.toml")).unwrap();

    let before = proxy.hits();
    let out = f
        .run_base(&["install", "0.9.0"], &srv.url())
        .env("HTTP_PROXY", proxy.url())
        .output()
        .unwrap();
    assert!(
        out.status.success()
            && proxy.hits() > before
            && f.data
                .join("versions/0.9.0")
                .join(Paths::bin_name())
                .is_file()
    );

    let auth_srv = spawn_auth_server(Some("self_tok_42"), 403, 1_999_999_999);
    let before = proxy.hits();
    let out = f
        .cmd(&[
            "--token",
            "self_tok_42",
            "--proxy",
            &proxy.url(),
            "self-update",
            "--check",
        ])
        .env("NSHVM_SELF_UPDATE_BASE", auth_srv.url())
        .output()
        .unwrap();
    assert!(out.status.success() && text(&out.stdout).contains("v0.9.0") && proxy.hits() > before);
    assert_eq!(
        auth_srv.requests()[0].auth.as_deref(),
        Some("Bearer self_tok_42")
    );
}

#[test]
fn concurrent_multi_version_install_succeeds_and_handles_partial_failure() {
    let f = Fixture::new();
    let srv = spawn_release_server(
        "nsh",
        &[("0.8.0", false), ("0.9.0", false), ("0.10.0", false)],
    );
    let out = f
        .run_base(
            &["install", "0.8.0", "v0.8.0", "0.9.0", "0.10.0"],
            &srv.url(),
        )
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_clean_non_tty(&out);
    let stderr = text(&out.stderr);
    for ver in ["v0.8.0", "v0.9.0", "v0.10.0"] {
        assert!(
            stderr.contains(&format!("{ver}: Fetching checksum"))
                && stderr.contains(&format!("{ver}: Downloading "))
                && stderr.contains(&format!("{ver}: Verifying SHA-256"))
                && stderr.contains(&format!("{ver}: Extracting ")),
            "missing stage logs for {ver} in stderr: {stderr}"
        );
    }

    let lines: Vec<String> = text(&out.stdout).lines().map(str::to_string).collect();
    assert_eq!(lines.len(), 3);
    assert!(
        lines[0].contains("v0.8.0") && lines[1].contains("v0.9.0") && lines[2].contains("v0.10.0")
    );
    for ver in ["0.8.0", "0.9.0", "0.10.0"] {
        let bin = f.data.join("versions").join(ver).join(Paths::bin_name());
        assert!(bin.is_file());
        #[cfg(unix)]
        assert_eq!(
            text(&Command::new(&bin).output().unwrap().stdout),
            format!("nsh {ver}")
        );
    }
    assert!(fs::read_dir(f.data.join("versions"))
        .unwrap()
        .flatten()
        .all(|e| !e.file_name().to_string_lossy().starts_with(".tmp-")));

    let f2 = Fixture::new();
    f2.add_release("0.8.0", false, false);
    f2.add_release("0.9.0", true, false);
    f2.add_release("0.10.0", false, false);
    let out = f2.run(&["install", "0.8.0", "0.9.0", "0.10.0"]);
    assert!(!out.status.success());
    assert_clean_non_tty(&out);
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("1 of 3 version(s) failed")
            && stderr.contains("Installed nsh v0.8.0")
            && stderr.contains("Installed nsh v0.10.0")
    );
    assert!(stderr.contains("Failed to install nsh v0.9.0") && stderr.contains("sha256 mismatch"));
    assert!(
        f2.data
            .join("versions/0.8.0")
            .join(Paths::bin_name())
            .is_file()
            && f2
                .data
                .join("versions/0.10.0")
                .join(Paths::bin_name())
                .is_file()
    );
    assert!(!f2.data.join("versions/0.9.0").exists());
    assert!(fs::read_dir(f2.data.join("versions"))
        .unwrap()
        .flatten()
        .all(|e| !e.file_name().to_string_lossy().starts_with(".tmp-")));
}

#[derive(Debug)]
struct RecordingTerm {
    lines: Arc<Mutex<Vec<String>>>,
}

impl TermLike for RecordingTerm {
    fn width(&self) -> u16 {
        120
    }

    fn move_cursor_up(&self, _n: usize) -> io::Result<()> {
        Ok(())
    }

    fn move_cursor_down(&self, _n: usize) -> io::Result<()> {
        Ok(())
    }

    fn move_cursor_right(&self, _n: usize) -> io::Result<()> {
        Ok(())
    }

    fn move_cursor_left(&self, _n: usize) -> io::Result<()> {
        Ok(())
    }

    fn write_line(&self, s: &str) -> io::Result<()> {
        self.lines.lock().unwrap().push(s.to_string());
        Ok(())
    }

    fn write_str(&self, s: &str) -> io::Result<()> {
        self.lines.lock().unwrap().push(s.to_string());
        Ok(())
    }

    fn clear_line(&self) -> io::Result<()> {
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

struct SlowReader {
    inner: Cursor<Vec<u8>>,
    delay: Duration,
    chunk_size: usize,
}

impl Read for SlowReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let max = buf.len().min(self.chunk_size);
        let n = self.inner.read(&mut buf[..max])?;
        if n > 0 && !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        Ok(n)
    }
}

struct MemoryReleaseBackend {
    version: Version,
    asset: String,
    archive: Vec<u8>,
    sha256_line: String,
    report_len: bool,
    read_delay: Duration,
}

impl ReleaseBackend for MemoryReleaseBackend {
    fn fetch_release_infos(&self, _limit: usize) -> nshvm::Result<Vec<ReleaseInfo>> {
        Ok(vec![ReleaseInfo {
            version: self.version.clone(),
            is_lts: false,
        }])
    }

    fn open_asset(&self, _version: &Version, file: &str) -> nshvm::Result<AssetStream> {
        if file == format!("{}.sha256", self.asset) {
            let data = self.sha256_line.as_bytes().to_vec();
            let len = Some(data.len() as u64);
            Ok(AssetStream {
                reader: Box::new(Cursor::new(data)),
                len,
            })
        } else if file == self.asset {
            let len = self.report_len.then_some(self.archive.len() as u64);
            let reader: Box<dyn Read + Send + Sync> = if self.read_delay.is_zero() {
                Box::new(Cursor::new(self.archive.clone()))
            } else {
                Box::new(SlowReader {
                    inner: Cursor::new(self.archive.clone()),
                    delay: self.read_delay,
                    chunk_size: (self.archive.len() / 3).max(1),
                })
            };
            Ok(AssetStream { reader, len })
        } else {
            anyhow::bail!("unexpected asset: {file}");
        }
    }
}

#[test]
fn self_update_uses_progress_bar_with_known_and_unknown_content_length() {
    let f = Fixture::new();
    let target = f.bin_dir.join(self_update::bin_name_for(OS));
    fs::write(&target, b"old nshvm").unwrap();

    // 1. Known Content-Length -> determinate progress bar path
    let (asset, archive, sha) = build_archive("nshvm", "2.0.0", false);
    let backend = MemoryReleaseBackend {
        version: Version::parse("2.0.0").unwrap(),
        asset: asset.clone(),
        archive,
        sha256_line: format!("{sha}  {asset}\n"),
        report_len: true,
        read_delay: Duration::from_millis(25),
    };
    let rendered = Arc::new(Mutex::new(Vec::new()));
    let term = RecordingTerm {
        lines: Arc::clone(&rendered),
    };
    let mp =
        MultiProgress::with_draw_target(ProgressDrawTarget::term_like_with_hz(Box::new(term), 60));
    let out = self_update::run_with_multi(
        &backend,
        Version::parse("1.0.0").unwrap(),
        &target,
        OS,
        ARCH,
        false,
        None,
        Some(&mp),
    )
    .unwrap();
    assert!(out.contains("Updated nshvm from v1.0.0 to v2.0.0"));
    let joined = rendered.lock().unwrap().join("\n");
    assert!(
        joined.contains("Checking latest nshvm release...")
            && joined.contains("v2.0.0: Fetching checksum")
            && joined.contains("v2.0.0: Downloading ")
            && joined.contains("v2.0.0: Verifying SHA-256")
            && joined.contains("v2.0.0: Extracting ")
            && joined.contains("v2.0.0: Installing "),
        "missing stage logs in rendered output: {joined}"
    );
    assert!(
        joined.contains("v2.0.0") && joined.contains('%') && joined.contains('['),
        "expected determinate progress bar rendering for self-update, got: {joined}"
    );

    // 2. Missing Content-Length -> spinner path with steady tick
    let (asset2, archive2, sha2) = build_archive("nshvm", "2.1.0", false);
    let spinner_backend = MemoryReleaseBackend {
        version: Version::parse("2.1.0").unwrap(),
        asset: asset2.clone(),
        archive: archive2,
        sha256_line: format!("{sha2}  {asset2}\n"),
        report_len: false,
        read_delay: Duration::from_millis(60),
    };
    let spinner_rendered = Arc::new(Mutex::new(Vec::new()));
    let spinner_term = RecordingTerm {
        lines: Arc::clone(&spinner_rendered),
    };
    let spinner_mp = MultiProgress::with_draw_target(ProgressDrawTarget::term_like_with_hz(
        Box::new(spinner_term),
        60,
    ));
    let out2 = self_update::run_with_multi(
        &spinner_backend,
        Version::parse("2.0.0").unwrap(),
        &target,
        OS,
        ARCH,
        false,
        Some("2.1.0"),
        Some(&spinner_mp),
    )
    .unwrap();
    assert!(out2.contains("Updated nshvm from v2.0.0 to v2.1.0"));
    let joined2 = spinner_rendered.lock().unwrap().join("\n");
    assert!(
        joined2.contains("v2.1.0: Fetching checksum")
            && joined2.contains("v2.1.0: Downloading ")
            && joined2.contains("v2.1.0: Verifying SHA-256")
            && joined2.contains("v2.1.0: Extracting ")
            && joined2.contains("v2.1.0: Installing "),
        "missing stage logs in spinner output: {joined2}"
    );
    assert!(
        joined2.contains("v2.1.0") && !joined2.contains('%') && joined2.contains("/s)"),
        "expected spinner progress rendering without percent bar, got: {joined2}"
    );
}

#[test]
fn status_logs_go_to_stderr_without_polluting_stdout_across_install_use_and_self_update() {
    let f = Fixture::new();
    let srv = spawn_release_server("nsh", &[("0.8.0", false), ("0.9.0", false)]);

    // 1. `install --latest`: remote resolution + download pipeline logged to stderr, stdout clean
    let inst = f
        .run_base(&["install", "--latest"], &srv.url())
        .output()
        .unwrap();
    assert!(inst.status.success());
    assert_clean_non_tty(&inst);
    let inst_stderr = text(&inst.stderr);
    assert!(
        inst_stderr.contains("Resolving latest nsh release...")
            && inst_stderr.contains("v0.9.0: Fetching checksum")
            && inst_stderr.contains("v0.9.0: Downloading ")
            && inst_stderr.contains("v0.9.0: Verifying SHA-256")
            && inst_stderr.contains("v0.9.0: Extracting ")
            && inst_stderr.contains("v0.9.0: Installing..."),
        "install stderr: {inst_stderr}"
    );
    assert!(text(&inst.stdout).contains("Installed nsh v0.9.0"));

    // 2. `use` triggering auto-install: logs to stderr, stdout has only install/use summary
    let use_auto = f.run_base(&["use", "0.8.0"], &srv.url()).output().unwrap();
    assert!(use_auto.status.success());
    assert_clean_non_tty(&use_auto);
    let use_stderr = text(&use_auto.stderr);
    assert!(
        use_stderr.contains("nsh v0.8.0 is not installed; installing...")
            && use_stderr.contains("v0.8.0: Fetching checksum")
            && use_stderr.contains("v0.8.0: Downloading ")
            && use_stderr.contains("v0.8.0: Verifying SHA-256")
            && use_stderr.contains("v0.8.0: Extracting ")
            && use_stderr.contains("v0.8.0: Installing..."),
        "use auto-install stderr: {use_stderr}"
    );
    let use_stdout = text(&use_auto.stdout);
    assert!(use_stdout.contains("Installed nsh v0.8.0") && use_stdout.contains("Using nsh v0.8.0"));

    // 3. `use` for already-installed version: stderr remains completely empty
    let use_cached = f.run_base(&["use", "0.8.0"], &srv.url()).output().unwrap();
    assert!(use_cached.status.success());
    assert!(
        text(&use_cached.stderr).is_empty(),
        "unexpected stderr for already-installed use: {}",
        text(&use_cached.stderr)
    );
    assert!(text(&use_cached.stdout).contains("Using nsh v0.8.0"));

    // 4. `self-update --check` and `self-update`: stderr has stage logs, stdout stays clean
    let self_srv = spawn_release_server("nshvm", &[("9.0.0", false)]);
    let target = f.bin_dir.join(self_update::bin_name_for(OS));
    fs::write(&target, b"old nshvm").unwrap();

    let chk = f
        .cmd(&["self-update", "--check"])
        .env("NSHVM_SELF_UPDATE_BASE", self_srv.url())
        .env("NSHVM_SELF_UPDATE_TARGET", &target)
        .output()
        .unwrap();
    assert!(chk.status.success());
    assert_clean_non_tty(&chk);
    assert!(text(&chk.stderr).contains("Checking latest nshvm release..."));
    assert!(text(&chk.stdout).contains("Update available: nshvm"));

    let upd = f
        .cmd(&["self-update"])
        .env("NSHVM_SELF_UPDATE_BASE", self_srv.url())
        .env("NSHVM_SELF_UPDATE_TARGET", &target)
        .output()
        .unwrap();
    assert!(upd.status.success());
    assert_clean_non_tty(&upd);
    let upd_stderr = text(&upd.stderr);
    assert!(
        upd_stderr.contains("Checking latest nshvm release...")
            && upd_stderr.contains("v9.0.0: Fetching checksum")
            && upd_stderr.contains("v9.0.0: Downloading ")
            && upd_stderr.contains("v9.0.0: Verifying SHA-256")
            && upd_stderr.contains("v9.0.0: Extracting ")
            && upd_stderr.contains("v9.0.0: Installing "),
        "self-update stderr: {upd_stderr}"
    );
    assert!(text(&upd.stdout).contains("Updated nshvm from"));
}

#[test]
fn http_and_socks5_proxy_routing_bypass_and_cli_precedence() {
    let srv = spawn_release_server("nsh", &[("0.9.0", false)]);
    let releases_url = format!("{}/releases.json", srv.url());

    // 1. HttpClient with no_system_proxy honors env HTTP_PROXY and NO_PROXY (exact & CIDR)
    let http_proxy = MockProxy::spawn();
    let client_env_http = HttpClient::new(NetworkConfig {
        no_system_proxy: true,
        env_http_proxy: Some(http_proxy.url()),
        ..Default::default()
    });
    let body = client_env_http.get_text(&releases_url, None).unwrap();
    assert!(body.contains("v0.9.0") && http_proxy.hits() == 1);

    let client_no_proxy_cidr = HttpClient::new(NetworkConfig {
        no_system_proxy: true,
        env_http_proxy: Some(http_proxy.url()),
        env_no_proxy: Some("127.0.0.0/8".into()),
        ..Default::default()
    });
    let body = client_no_proxy_cidr.get_text(&releases_url, None).unwrap();
    assert!(body.contains("v0.9.0") && http_proxy.hits() == 1);

    // Explicit proxy overrides NO_PROXY=*
    let client_explicit_over_no_proxy = HttpClient::new(NetworkConfig {
        proxy: Some(http_proxy.url()),
        no_system_proxy: true,
        env_no_proxy: Some("*".into()),
        ..Default::default()
    });
    let body = client_explicit_over_no_proxy
        .get_text(&releases_url, None)
        .unwrap();
    assert!(body.contains("v0.9.0") && http_proxy.hits() == 2);

    // 2. HttpClient routes real HTTP traffic through local SOCKS5 proxy (both socks5:// and socks5h://)
    let socks_proxy = MockSocks5Proxy::spawn();
    let client_socks5 = HttpClient::new(NetworkConfig {
        proxy: Some(socks_proxy.url()),
        ..Default::default()
    });
    let body = client_socks5.get_text(&releases_url, None).unwrap();
    assert!(body.contains("v0.9.0") && socks_proxy.hits() == 1);

    let client_socks5h = HttpClient::new(NetworkConfig {
        proxy: Some(socks_proxy.socks5h_url()),
        ..Default::default()
    });
    let body = client_socks5h.get_text(&releases_url, None).unwrap();
    assert!(body.contains("v0.9.0") && socks_proxy.hits() == 2);

    let client_all_proxy_socks = HttpClient::new(NetworkConfig {
        no_system_proxy: true,
        env_all_proxy: Some(socks_proxy.url()),
        ..Default::default()
    });
    let body = client_all_proxy_socks
        .get_text(&releases_url, None)
        .unwrap();
    assert!(body.contains("v0.9.0") && socks_proxy.hits() == 3);

    // 3. CLI end-to-end: --proxy > config.toml > HTTP_PROXY, NO_PROXY direct, SOCKS5, and default system-proxy path
    let f = Fixture::new();
    let proxy_cli = MockProxy::spawn();
    let proxy_cfg = MockProxy::spawn();
    let proxy_env = MockProxy::spawn();

    fs::create_dir_all(&f.config).unwrap();
    fs::write(
        f.config.join("config.toml"),
        format!("proxy = \"{}\"\n", proxy_cfg.url()),
    )
    .unwrap();

    // --proxy beats config.toml and HTTP_PROXY
    let out = f
        .run_base(&["--proxy", &proxy_cli.url(), "list-remote"], &srv.url())
        .env("HTTP_PROXY", proxy_env.url())
        .output()
        .unwrap();
    assert!(
        out.status.success()
            && text(&out.stdout) == "v0.9.0"
            && proxy_cli.hits() == 1
            && proxy_cfg.hits() == 0
            && proxy_env.hits() == 0
    );

    // config.toml beats HTTP_PROXY
    let out = f
        .run_base(&["list-remote"], &srv.url())
        .env("HTTP_PROXY", proxy_env.url())
        .output()
        .unwrap();
    assert!(
        out.status.success()
            && text(&out.stdout) == "v0.9.0"
            && proxy_cfg.hits() == 1
            && proxy_env.hits() == 0
    );

    fs::remove_file(f.config.join("config.toml")).unwrap();

    // NO_PROXY bypasses HTTP_PROXY -> direct to MockServer
    let out = f
        .run_base(&["list-remote"], &srv.url())
        .env("HTTP_PROXY", proxy_env.url())
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    assert!(out.status.success() && text(&out.stdout) == "v0.9.0" && proxy_env.hits() == 0);

    // CLI --proxy with socks5:// and socks5h:// routes through MockSocks5Proxy
    let before_socks = socks_proxy.hits();
    let out = f
        .run_base(&["--proxy", &socks_proxy.url(), "list-remote"], &srv.url())
        .output()
        .unwrap();
    assert!(
        out.status.success()
            && text(&out.stdout) == "v0.9.0"
            && socks_proxy.hits() == before_socks + 1
    );

    let out = f
        .run_base(
            &["--proxy", &socks_proxy.socks5h_url(), "list-remote"],
            &srv.url(),
        )
        .output()
        .unwrap();
    assert!(
        out.status.success()
            && text(&out.stdout) == "v0.9.0"
            && socks_proxy.hits() == before_socks + 2
    );

    // Without NSHVM_NO_SYSTEM_PROXY, default reqwest system-proxy path still honors HTTP_PROXY and NO_PROXY
    let mut cmd_sys = f.run_base(&["list-remote"], &srv.url());
    cmd_sys
        .env_remove("NSHVM_NO_SYSTEM_PROXY")
        .env("HTTP_PROXY", proxy_env.url());
    let out = cmd_sys.output().unwrap();
    assert!(out.status.success() && text(&out.stdout) == "v0.9.0" && proxy_env.hits() == 1);

    let mut cmd_sys_bypass = f.run_base(&["list-remote"], &srv.url());
    cmd_sys_bypass
        .env_remove("NSHVM_NO_SYSTEM_PROXY")
        .env("HTTP_PROXY", proxy_env.url())
        .env("NO_PROXY", "127.0.0.1");
    let out = cmd_sys_bypass.output().unwrap();
    assert!(out.status.success() && text(&out.stdout) == "v0.9.0" && proxy_env.hits() == 1);
}
