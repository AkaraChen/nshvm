mod common;

use std::fs;
#[cfg(unix)]
use std::process::Command;
use std::process::Output;

use common::{spawn_release_server, text, Fixture, MockProxy, MockServer};
use nshvm::config::Config;
use nshvm::net::{HttpClient, NetworkConfig};
use nshvm::paths::Paths;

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
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        !s.contains('\x1b') && !s.contains('\r'),
        "progress bar polluted stdout: {s:?}"
    );
}

#[test]
fn config_toml_parse_proxy_rules_and_token_redaction() {
    let cfg = Config::parse(
        "# comment\ntoken = \"ghp_config_token_123\" # trailing\nproxy = 'http://127.0.0.1:7890'\nunknown_key = \"ignored\"\n",
    )
    .unwrap();
    assert_eq!(cfg.token.as_deref(), Some("ghp_config_token_123"));
    assert_eq!(cfg.proxy.as_deref(), Some("http://127.0.0.1:7890"));

    let net = NetworkConfig {
        env_http_proxy: Some("http://http-proxy:8080".into()),
        env_https_proxy: Some("http://https-proxy:8443".into()),
        env_all_proxy: Some("http://all-proxy:1080".into()),
        env_no_proxy: Some("localhost, 127.0.0.1, .internal.example.com, bypass.org:9000".into()),
        ..Default::default()
    };
    for (url, want) in [
        (
            "https://api.github.com/repos/longbridge/nsh/releases",
            Some("http://https-proxy:8443"),
        ),
        (
            "http://example.com/releases.json",
            Some("http://http-proxy:8080"),
        ),
        ("http://localhost:8080/releases.json", None),
        ("http://127.0.0.1:12345/test", None),
        ("https://api.internal.example.com/v1", None),
        (
            "https://notinternal.example.com/v1",
            Some("http://https-proxy:8443"),
        ),
        ("http://bypass.org:9000/a", None),
        ("http://bypass.org:8080/a", Some("http://http-proxy:8080")),
    ] {
        assert_eq!(net.proxy_for_url(url), want, "url={url}");
    }

    let explicit = NetworkConfig {
        proxy: Some("http://custom-proxy:9999".into()),
        ..net
    };
    assert_eq!(
        explicit.proxy_for_url("http://127.0.0.1:12345/test"),
        Some("http://custom-proxy:9999")
    );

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
    assert!(out.status.success() && text(&out.stderr).is_empty());
    assert_clean_non_tty(&out);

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
