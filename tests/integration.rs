mod common;

use std::env::consts::{ARCH, OS};
use std::fs;
use std::path::Path;
#[cfg(unix)]
use std::process::Command;
use std::process::Output;
use std::sync::Arc;

use common::{text, write_release, Fixture, MockServer};
use nshvm::net::HttpClient;
use nshvm::paths::Paths;
use nshvm::release::{asset_name_for, download_and_install, ReleaseSource};
use nshvm::self_update;
use nshvm::shell::{
    remove_rc_block, render_rc_block, upsert_rc_block, Shell, BLOCK_END, BLOCK_START,
};
use nshvm::version::{
    find_version_file, highest_matching, resolve_version_spec, Version, VersionSource, VersionSpec,
};
use tempfile::TempDir;

#[test]
fn version_parse_compare_and_spec_ranges() {
    let v09 = Version::parse("0.9.0").unwrap();
    assert_eq!(v09, Version::parse("  v0.9.0\n").unwrap());
    assert_eq!(v09.to_string(), "0.9.0");
    assert!(v09 < Version::parse("v0.10.0").unwrap());
    assert!(Version::parse("0.10.0").unwrap() < Version::parse("1.0.0").unwrap());
    let bad_vers = [
        "",
        " ",
        "v",
        "0.9",
        "0.9.0.1",
        "lts",
        "^0.9.0",
        "~1.0.0",
        "1.2.3-beta",
        "0.9.0\n0.10.0",
    ];
    assert!(bad_vers.iter().all(|b| Version::parse(b).is_err()));

    assert_eq!(
        VersionSpec::parse("0.9.0").unwrap(),
        VersionSpec::Exact(v09.clone())
    );
    assert_eq!(
        VersionSpec::parse("v0.9.0").unwrap(),
        VersionSpec::Exact(v09)
    );
    assert_eq!(VersionSpec::parse("LATEST").unwrap(), VersionSpec::Latest);
    assert_eq!(VersionSpec::parse("LTS").unwrap(), VersionSpec::Lts);
    assert_eq!(
        VersionSpec::parse("prod").unwrap(),
        VersionSpec::Alias("prod".into())
    );
    assert_eq!(
        VersionSpec::parse("v-prod").unwrap(),
        VersionSpec::Alias("v-prod".into())
    );

    let versions: Vec<Version> = ["0.7.0", "0.8.0", "0.8.2", "0.9.0", "0.9.3", "1.0.0"]
        .into_iter()
        .map(|s| Version::parse(s).unwrap())
        .collect();
    for (raw, want) in [
        ("^0.8", "0.8.2"),
        ("~0.8.0", "0.8.2"),
        ("0.8", "0.8.2"),
        ("v0.9", "0.9.3"),
        ("0.9", "0.9.3"),
        (">=0.8.0 <0.9.0", "0.8.2"),
        (">= 0.8.0 < 0.8.2", "0.8.0"),
        (">=0.8.0, <0.9.3", "0.9.0"),
        ("1", "1.0.0"),
    ] {
        let VersionSpec::Range { req, .. } = VersionSpec::parse(raw).unwrap() else {
            panic!("{raw}")
        };
        assert_eq!(
            highest_matching(&versions, &req),
            Some(Version::parse(want).unwrap()),
            "{raw}"
        );
    }
    let bad_specs = [
        "", " ", "0.9.0.1", "^", ">=", "foo/bar", "../etc", "0.8\n0.9",
    ];
    assert!(bad_specs.iter().all(|b| VersionSpec::parse(b).is_err()));
}

#[test]
fn version_file_upward_and_three_tier_resolution() {
    let tmp = TempDir::new().unwrap();
    let (proj, def) = (
        tmp.path().join("proj/sub"),
        tmp.path().join("config/default"),
    );
    fs::create_dir_all(&proj).unwrap();

    let err = format!("{:#}", resolve_version_spec(None, &proj, &def).unwrap_err());
    assert!(err.contains("NSH_VERSION") && err.contains(".nsh_version") && err.contains("default"));

    fs::create_dir_all(def.parent().unwrap()).unwrap();
    fs::write(&def, "0.7.0\n").unwrap();
    let v = |s| VersionSpec::Exact(Version::parse(s).unwrap());
    assert_eq!(
        resolve_version_spec(None, &proj, &def).unwrap(),
        (v("0.7.0"), VersionSource::Default(def.clone()))
    );

    let outer = tmp.path().join(".nsh_version");
    fs::write(&outer, "0.7.5\n").unwrap();
    assert_eq!(find_version_file(&proj), Some(outer));

    let nearer = tmp.path().join("proj/.nsh_version");
    fs::write(&nearer, "v0.8.0\n").unwrap();
    assert_eq!(find_version_file(&proj), Some(nearer.clone()));
    assert_eq!(
        resolve_version_spec(None, &proj, &def).unwrap(),
        (v("0.8.0"), VersionSource::File(nearer))
    );
    assert_eq!(
        resolve_version_spec(Some("v0.9.0"), &proj, &def).unwrap(),
        (v("0.9.0"), VersionSource::Env)
    );
}

#[test]
fn asset_name_mapping_all_platforms() {
    for (os, arch, nsh, nshvm) in [
        (
            "macos",
            "x86_64",
            "nsh-macos-x86_64.tar.gz",
            "nshvm-macos-x86_64.tar.gz",
        ),
        (
            "macos",
            "aarch64",
            "nsh-macos-arm64.tar.gz",
            "nshvm-macos-arm64.tar.gz",
        ),
        (
            "linux",
            "x86_64",
            "nsh-linux-x86_64.tar.gz",
            "nshvm-linux-x86_64.tar.gz",
        ),
        (
            "linux",
            "aarch64",
            "nsh-linux-arm64.tar.gz",
            "nshvm-linux-arm64.tar.gz",
        ),
        (
            "windows",
            "x86_64",
            "nsh-windows-x86_64.zip",
            "nshvm-windows-x86_64.zip",
        ),
        (
            "windows",
            "aarch64",
            "nsh-windows-arm64.zip",
            "nshvm-windows-arm64.zip",
        ),
    ] {
        assert_eq!(asset_name_for(os, arch).unwrap(), nsh);
        assert_eq!(self_update::asset_name_for(os, arch).unwrap(), nshvm);
    }
    assert!(
        asset_name_for("freebsd", "x86_64").is_err() && asset_name_for("linux", "riscv64").is_err()
    );
    assert!(self_update::asset_name_for("freebsd", "x86_64").is_err());
}

#[test]
fn sha256_mismatch_rejects_install_and_cleans_temp() {
    let f = Fixture::new();
    let paths = Paths {
        data_dir: f.data.clone(),
        config_dir: f.config.clone(),
    };
    let (expected, actual) = f.add_release("0.9.0", true, false);
    let ver = Version::parse("0.9.0").unwrap();
    let src = ReleaseSource::local_dir(f.releases);
    let err = format!(
        "{:#}",
        download_and_install(&*src, &ver, &paths, OS, ARCH, None).unwrap_err()
    );
    assert!(
        err.contains(&expected) && err.contains(&actual),
        "err: {err}"
    );
    assert!(
        !paths.version_dir(&ver).exists()
            && fs::read_dir(paths.versions_dir()).unwrap().next().is_none()
    );
}

#[test]
fn offline_e2e_install_list_use_current_default_uninstall_and_nested() {
    let f = Fixture::new();
    f.add_release("0.8.0", false, false);
    f.add_release("0.9.0", false, true); // nested nsh/bin/nsh
    f.write_releases_json(
        r#"[{"tag_name":"v0.9.0"},{"tag_name":"v0.8.0"},{"tag_name":"v0.7.0","draft":true}]"#,
    );

    assert_eq!(f.ok(&["list-remote", "--limit", "2"]), "v0.9.0\nv0.8.0");
    f.ok(&["install", "v0.8.0"]);
    f.ok(&["install", "--latest"]);
    let nested_bin = f.data.join("versions").join("0.9.0").join("bin");
    assert!(nested_bin.join(Paths::bin_name()).is_file());
    #[cfg(unix)]
    assert_eq!(
        text(
            &Command::new(nested_bin.join(Paths::bin_name()))
                .output()
                .unwrap()
                .stdout
        ),
        "nsh 0.9.0"
    );
    assert_eq!(f.ok(&["list"]), "v0.8.0\nv0.9.0");

    f.ok(&["default", "0.8.0"]);
    fs::write(f.tmp.path().join("work/.nsh_version"), "v0.9.0\n").unwrap();
    assert!(f.ok(&["use"]).contains(&nested_bin.display().to_string()));
    assert!(f.ok(&["current"]).contains("v0.9.0"));

    let err = f.err(&["use", "0.7.0"]);
    assert!(
        err.contains("v0.8.0") && err.contains("v0.9.0") && !f.data.join("versions/0.7.0").exists()
    );
    f.ok(&["uninstall", "0.8.0"]);
    assert_eq!(f.ok(&["list"]), "v0.9.0");
}

#[test]
fn list_remote_filters_leading_prerelease_and_draft_across_pages() {
    let mut items: Vec<String> = (0..25)
        .map(|i| format!(r#"{{"tag_name":"nightly-{i}","prerelease":true}}"#))
        .chain((0..5).map(|i| format!(r#"{{"tag_name":"v0.9.{i}","draft":true}}"#)))
        .collect();
    items.extend([
        r#"{"tag_name":"v0.9.0"}"#.into(),
        r#"{"tag_name":"nightly","prerelease":true}"#.into(),
        r#"{"tag_name":"v0.8.1"}"#.into(),
        r#"{"tag_name":"v0.8.0"}"#.into(),
        r#"{"tag_name":"v0.7.0"}"#.into(),
    ]);

    let srv = MockServer::spawn(move |req| {
        let q = req.path.split_once('?').map_or("", |(_, q)| q);
        let (mut per_page, mut page) = (30usize, 1usize);
        for (k, v) in q.split('&').filter_map(|p| p.split_once('=')) {
            if k == "per_page" {
                per_page = v.parse().unwrap_or(per_page);
            }
            if k == "page" {
                page = v.parse().unwrap_or(page);
            }
        }
        let start = page.saturating_sub(1).saturating_mul(per_page);
        let slice = items
            .get(start..(start + per_page).min(items.len()))
            .unwrap_or(&[]);
        (200, vec![], format!("[{}]", slice.join(",")).into_bytes())
    });

    let src = ReleaseSource::http(
        srv.url(),
        format!("{}/download", srv.url()),
        true,
        Arc::new(HttpClient::default()),
    );
    assert!(src.fetch_releases(0).unwrap().is_empty() && srv.requests().is_empty());
    assert_eq!(
        src.fetch_releases(1).unwrap(),
        vec![Version::parse("0.9.0").unwrap()]
    );
    let reqs = srv.requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].path.contains("page=1") && reqs[1].path.contains("page=2"));
    assert_eq!(
        src.fetch_releases(3).unwrap(),
        ["0.9.0", "0.8.1", "0.8.0"]
            .into_iter()
            .map(|s| Version::parse(s).unwrap())
            .collect::<Vec<_>>()
    );

    let f = Fixture::new();
    f.write_releases_json(
        r#"[{"tag_name":"nightly","prerelease":true},{"tag_name":"v0.9.1","draft":true},{"tag_name":"v0.9.0"},{"tag_name":"v0.8.1"},{"tag_name":"v0.8.0"}]"#,
    );
    assert_eq!(f.ok(&["list-remote", "--limit", "1"]), "v0.9.0");
    assert_eq!(
        f.ok(&["list-remote", "--limit", "3"]),
        "v0.9.0\nv0.8.1\nv0.8.0"
    );
}

fn run_self_update(f: &Fixture, base: &Path, target: &Path, args: &[&str]) -> Output {
    let mut all = vec!["self-update"];
    all.extend_from_slice(args);
    f.cmd(&all)
        .env("NSHVM_SELF_UPDATE_BASE", base)
        .env("NSHVM_SELF_UPDATE_TARGET", target)
        .output()
        .unwrap()
}

#[test]
fn self_update_up_to_date_check_replace_nested_and_sha256_mismatch() {
    let f = Fixture::new();
    let self_rel = f.tmp.path().join("self-releases");
    fs::create_dir_all(&self_rel).unwrap();
    let target = f.bin_dir.join(self_update::bin_name_for(OS));
    let orig = b"#!/bin/sh\necho original nshvm\n";
    fs::write(&target, orig).unwrap();

    fs::write(
        self_rel.join("releases.json"),
        format!(r#"[{{"tag_name":"v{}"}}]"#, env!("CARGO_PKG_VERSION")),
    )
    .unwrap();
    for args in [&["--check"][..], &[][..]] {
        let out = run_self_update(&f, &self_rel, &target, args);
        assert!(
            out.status.success()
                && text(&out.stdout).contains("already up to date")
                && fs::read(&target).unwrap() == orig
        );
    }

    let (exp, act) = write_release(&self_rel, "nshvm", "9.0.0", true, false);
    fs::write(self_rel.join("releases.json"), r#"[{"tag_name":"v9.0.0"}]"#).unwrap();
    let bad = run_self_update(&f, &self_rel, &target, &[]);
    let err = text(&bad.stderr);
    assert!(
        !bad.status.success()
            && err.contains("sha256 mismatch")
            && err.contains(&exp)
            && err.contains(&act)
    );
    assert_eq!(fs::read(&target).unwrap(), orig);

    write_release(&self_rel, "nshvm", "9.0.0", false, false);
    write_release(&self_rel, "nshvm", "9.1.0", false, true);
    let chk = run_self_update(&f, &self_rel, &target, &["--check"]);
    assert!(
        chk.status.success()
            && text(&chk.stdout).contains("Update available")
            && fs::read(&target).unwrap() == orig
    );

    assert!(run_self_update(&f, &self_rel, &target, &[])
        .status
        .success());
    assert!(fs::read_to_string(&target).unwrap().contains("nshvm 9.0.0"));
    #[cfg(unix)]
    assert_eq!(
        text(&Command::new(&target).output().unwrap().stdout),
        "nshvm 9.0.0"
    );

    assert!(
        run_self_update(&f, &self_rel, &target, &["--version", "9.1.0"])
            .status
            .success()
    );
    assert!(fs::read_to_string(&target).unwrap().contains("nshvm 9.1.0"));
    assert_eq!(fs::read_dir(&f.bin_dir).unwrap().count(), 1);
}

#[test]
fn shell_env_scripts_auto_detect_and_multishell_symlink() {
    let f = Fixture::new();
    f.ok(&["env", "--shell", "bash"]); // succeeds before any version is installed
    f.add_release("0.9.0", false, false);
    f.ok(&["install", "0.9.0"]);
    f.ok(&["default", "0.9.0"]);

    for (shell, base_need, cd_need, absent) in [
        (
            "bash",
            "export NSHVM_MULTISHELL_PATH='",
            "builtin cd \"$@\"",
            "__nshvm_use_on_cd",
        ),
        (
            "zsh",
            "export PATH='",
            "chpwd_functions+=(_nshvm_autoload_hook)",
            "chpwd_functions",
        ),
        (
            "fish",
            "set -gx NSHVM_MULTISHELL_PATH '",
            "--on-variable PWD",
            "--on-variable PWD",
        ),
        (
            "powershell",
            "[System.IO.Path]::PathSeparator",
            "Set-Alias -Name cd -Value Set-LocationWithNshvm",
            "Set-LocationWithNshvm",
        ),
        (
            "pwsh",
            "$env:NSHVM_MULTISHELL_PATH = '",
            "function Set-LocationWithNshvm",
            "Set-LocationWithNshvm",
        ),
    ] {
        let plain = f.ok(&["env", "--shell", shell]);
        assert!(
            plain.contains(base_need) && !plain.contains(absent),
            "{shell}: {plain}"
        );
        let with_cd = f.ok(&["env", "--shell", shell, "--use-on-cd"]);
        assert!(
            with_cd.contains(cd_need)
                && with_cd.contains("nshvm use --silent-if-unchanged --no-install"),
            "{shell}: {with_cd}"
        );
    }

    let bash_out = f.ok(&["env", "--shell", "bash"]);
    let ms = bash_out
        .lines()
        .find_map(|l| {
            l.strip_prefix("export NSHVM_MULTISHELL_PATH='")?
                .strip_suffix('\'')
        })
        .unwrap();
    assert!(nshvm::paths::same_target(
        Path::new(ms),
        &f.data.join("versions/0.9.0")
    ));

    assert!(text(
        &f.cmd(&["env"])
            .env("SHELL", "/usr/bin/zsh")
            .output()
            .unwrap()
            .stdout
    )
    .contains("export NSHVM_MULTISHELL_PATH='"));
    assert!(text(
        &f.cmd(&["env", "--use-on-cd"])
            .env("SHELL", "/usr/local/bin/fish")
            .output()
            .unwrap()
            .stdout
    )
    .contains("--on-variable PWD"));
    assert!(text(
        &f.cmd(&["env"])
            .env("PSModulePath", "/fake")
            .output()
            .unwrap()
            .stdout
    )
    .contains("$env:NSHVM_MULTISHELL_PATH"));
    assert!(f.err(&["env"]).contains("--shell"));
}

#[test]
fn shell_init_idempotency_dry_run_uninstall_all_shells_and_malformed_markers() {
    let f = Fixture::new();
    let bashrc = f.home.join(".bashrc");
    let orig = "# my custom bashrc\nexport EDITOR=vim\nalias ll='ls -la'\n";
    fs::write(&bashrc, orig).unwrap();

    assert!(f
        .ok(&["init", "--shell", "bash", "--dry-run"])
        .contains("[dry-run]"));
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), orig);

    f.ok(&["init", "--shell", "bash"]);
    let first = fs::read_to_string(&bashrc).unwrap();
    assert!(first.starts_with(orig) && first.matches(BLOCK_START).count() == 1);
    f.ok(&["setup", "--shell", "bash"]);
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), first);

    f.ok(&["init", "--shell", "bash", "--use-on-cd"]);
    let with_cd = fs::read_to_string(&bashrc).unwrap();
    assert!(
        with_cd.matches(BLOCK_START).count() == 1
            && with_cd.contains("--use-on-cd")
            && with_cd.contains("export EDITOR=vim")
    );

    f.ok(&["init", "--shell", "bash", "--uninstall", "--dry-run"]);
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), with_cd);
    f.ok(&["init", "--shell", "bash", "--uninstall"]);
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), orig);
    f.ok(&["init", "--shell", "bash", "--uninstall"]);

    assert!(f
        .cmd(&["init", "--use-on-cd"])
        .env("SHELL", "/bin/zsh")
        .output()
        .unwrap()
        .status
        .success());
    assert!(fs::read_to_string(f.home.join(".zshrc"))
        .unwrap()
        .contains("--shell zsh --use-on-cd"));
    f.ok(&["init", "--shell", "fish", "--dry-run"]);
    let fish_rc = f.home.join(".config/fish/config.fish");
    assert!(!fish_rc.exists());
    f.ok(&["init", "--shell", "fish", "--use-on-cd"]);
    assert!(fs::read_to_string(&fish_rc)
        .unwrap()
        .contains("nshvm env --shell fish --use-on-cd | source"));
    f.ok(&["setup", "--shell", "powershell", "--use-on-cd"]);
    let ps_rc = f.home.join(if cfg!(windows) {
        "Documents/PowerShell/Microsoft.PowerShell_profile.ps1"
    } else {
        ".config/powershell/Microsoft.PowerShell_profile.ps1"
    });
    assert!(fs::read_to_string(&ps_rc)
        .unwrap()
        .contains("Invoke-Expression"));

    let block = render_rc_block(Shell::Bash, true);
    let existing = format!("# before\nexport A=1\n\n{BLOCK_START}\neval \"$(nshvm env --shell bash)\"\n{BLOCK_END}\n\n# after\nexport B=2\n");
    let (cleaned, removed) = remove_rc_block(&upsert_rc_block(&existing, &block).unwrap()).unwrap();
    assert!(
        removed
            && !cleaned.contains(BLOCK_START)
            && cleaned.contains("# before\nexport A=1")
            && cleaned.contains("# after\nexport B=2")
    );
    let malformed = format!("# broken\n{BLOCK_START}\neval \"$(nshvm env)\"\n");
    assert!(upsert_rc_block(&malformed, &block).is_err() && remove_rc_block(&malformed).is_err());
}

#[cfg(unix)]
#[test]
fn real_bash_and_zsh_cd_hooks_switch_nsh_version() {
    let f = Fixture::new();
    for v in ["0.8.0", "0.9.0"] {
        f.add_release(v, false, false);
        f.ok(&["install", v]);
    }
    f.ok(&["default", "0.8.0"]);
    let (proj_a, proj_b, proj_missing, proj_latest) = (
        f.tmp.path().join("proj_a"),
        f.tmp.path().join("proj_b"),
        f.tmp.path().join("proj_missing"),
        f.tmp.path().join("proj_latest"),
    );
    for d in [&proj_a, &proj_b, &proj_missing, &proj_latest] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(proj_a.join(".nsh_version"), "0.9.0\n").unwrap();
    fs::write(proj_b.join(".nsh_version"), "0.8.0\n").unwrap();
    fs::write(proj_missing.join(".nsh_version"), "0.7.0\n").unwrap();
    fs::write(proj_latest.join(".nsh_version"), "latest\n").unwrap();

    let nshvm_dir = Path::new(env!("CARGO_BIN_EXE_nshvm")).parent().unwrap();
    let test_path = format!(
        "{}:{}",
        nshvm_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    for (sh, flags) in [("bash", &["-c"][..]), ("zsh", &["-f", "-c"][..])] {
        if Command::new(sh).arg("--version").output().is_err() {
            continue;
        }
        let script = format!(
            "set -e\neval \"$(nshvm env --shell {sh} --use-on-cd)\"\necho \"INIT:$(nsh)\"\ncd '{}'\necho \"A:$(nsh)\"\nOUT_SAME=\"$(cd .)\"\necho \"SAME:$OUT_SAME\"\ncd '{}'\necho \"B:$(nsh)\"\ncd '{}'\necho \"MISSING:$(nsh)\"\ncd '{}'\necho \"LATEST:$(nsh)\"\n",
            proj_a.display(),
            proj_b.display(),
            proj_missing.display(),
            proj_latest.display()
        );
        let out = Command::new(sh)
            .args(flags)
            .arg(&script)
            .current_dir(&f.work)
            .env("HOME", &f.home)
            .env("PATH", &test_path)
            .env("NSHVM_DATA_DIR", &f.data)
            .env("NSHVM_CONFIG_DIR", &f.config)
            .env("NSHVM_RELEASES_BASE", "http://127.0.0.1:1")
            .env("NSHVM_NO_SYSTEM_PROXY", "1")
            .env_remove("NSH_VERSION")
            .env_remove("NSHVM_MULTISHELL_PATH")
            .output()
            .unwrap();
        let stdout = text(&out.stdout);
        let stderr = text(&out.stderr);
        assert!(out.status.success(), "{sh}: {stdout} / {stderr}");
        assert!(
            stdout.contains("INIT:nsh 0.8.0")
                && stdout.contains("A:nsh 0.9.0")
                && stdout.contains("B:nsh 0.8.0")
                && stdout.contains("MISSING:nsh 0.8.0")
                && stdout.contains("LATEST:nsh 0.8.0"),
            "{sh}: {stdout}"
        );
        assert!(stdout.contains("SAME:\n") || stdout.ends_with("SAME:"));
        assert!(
            stderr.contains("warning:") && stderr.contains("0.7.0") && stderr.contains("latest"),
            "{sh} stderr: {stderr}"
        );
        assert!(!f.data.join("versions/0.7.0").exists());
    }
}

#[test]
fn alias_crud_persistence_and_resolution_across_commands() {
    let f = Fixture::new();
    f.add_release("0.8.0", false, false);
    f.add_release("0.9.0", false, false);
    f.write_releases_json(r#"[{"tag_name":"v0.9.0"},{"tag_name":"v0.8.0"}]"#);

    assert_eq!(f.ok(&["alias"]), "No aliases set.");
    f.ok(&["alias", "prod", "v0.8.0"]);
    assert_eq!(f.ok(&["alias", "prod"]), "prod -> 0.8.0");
    f.ok(&["install", "prod"]);
    assert_eq!(f.ok(&["list"]), "v0.8.0 (prod)");

    f.ok(&["alias", "default", "prod"]);
    assert_eq!(f.ok(&["list"]), "v0.8.0 (default, prod)");
    let cur = f.ok(&["current"]);
    assert!(cur.contains("v0.8.0") && cur.contains("alias: prod"));

    f.ok(&["alias", "prod", "0.9.0"]);
    assert!(f.ok(&["use", "prod"]).contains("Using nsh v0.9.0"));
    assert_eq!(f.ok(&["list"]), "v0.8.0\nv0.9.0 (default, prod)");

    fs::write(f.tmp.path().join("work/.nsh_version"), "prod\n").unwrap();
    assert!(f.ok(&["current"]).contains("alias: prod"));

    f.ok(&["alias", "a", "0.8.0"]);
    f.ok(&["alias", "b", "a"]);
    assert!(f.err(&["alias", "a", "b"]).contains("cyclic"));
    for bad in [
        &["alias", "latest", "0.8.0"],
        &["alias", "lts", "0.8.0"],
        &["alias", "v0.9", "0.8.0"],
        &["alias", "bad", "nonexistent"],
    ] {
        f.err(bad);
    }

    f.ok(&["unalias", "prod"]);
    f.err(&["alias", "prod"]);
    f.ok(&["unalias", "default"]);
    f.err(&["default"]);
}

#[test]
fn lts_latest_ranges_and_use_auto_install_with_offline_fallback() {
    let f = Fixture::new();
    for v in ["0.8.0", "0.8.1", "0.8.2", "0.9.0", "0.9.2"] {
        f.add_release(v, false, false);
    }
    f.add_release("0.9.1", true, false);
    f.write_releases_json(
        r#"[{"tag_name":"v1.0.0-rc.1","prerelease":true},{"tag_name":"v0.9.2"},{"tag_name":"v0.9.0"},{"tag_name":"v0.8.2","lts":true},{"tag_name":"v0.8.1"},{"tag_name":"v0.8.0"}]"#,
    );

    assert!(f.ok(&["install", "lts"]).contains("v0.8.2"));
    assert!(f.ok(&["install", "latest"]).contains("v0.9.2"));
    f.ok(&["default", "^0.8"]);
    assert_eq!(f.ok(&["default"]), "v0.8.2");

    let vf = f.tmp.path().join("work/.nsh_version");
    for (spec, want) in [
        ("^0.8", "v0.8.2"),
        ("~0.8.0", "v0.8.2"),
        ("0.8", "v0.8.2"),
        ("0.9", "v0.9.2"),
        ("lts", "v0.8.2"),
        ("latest", "v0.9.2"),
    ] {
        fs::write(&vf, format!("{spec}\n")).unwrap();
        assert!(f.ok(&["current"]).contains(want));
        assert!(f.ok(&["use"]).contains(&format!("Using nsh {want}")));
    }

    fs::write(&vf, ">=0.8.0 <0.8.2\n").unwrap();
    let cur = f.ok(&["current"]);
    assert!(cur.contains("v0.8.1") && cur.contains("not installed"));
    let u = f.ok(&["use"]);
    assert!(u.contains("Installed nsh v0.8.1") && u.contains("Using nsh v0.8.1"));
    assert!(f.ok(&["use", "0.9.0"]).contains("Installed nsh v0.9.0"));

    assert!(
        f.err(&["use", "0.9.1"]).contains("sha256 mismatch")
            && !f.data.join("versions/0.9.1").exists()
    );
    assert!(f.err(&["use", "0.7.0"]).contains("v0.8.2"));
    f.err(&["use", "^2.0"]);

    fs::remove_file(f.releases.join("releases.json")).unwrap();
    assert!(f.ok(&["use", "^0.8"]).contains("Using nsh v0.8.2"));
    f.err(&["use", "^3.0"]);

    for (json, ver) in [
        (
            r#"[{"tag_name":"v0.9.0","name":"v0.9.0"},{"tag_name":"v0.8.5","name":"v0.8.5 (LTS)"}]"#,
            "0.8.5",
        ),
        (
            r#"[{"tag_name":"v1.0.0-beta.1","prerelease":true},{"tag_name":"v0.9.0"},{"tag_name":"v0.8.0"}]"#,
            "0.9.0",
        ),
    ] {
        let fx = Fixture::new();
        fx.add_release(ver, false, false);
        fx.write_releases_json(json);
        assert!(fx.ok(&["install", "lts"]).contains(&format!("v{ver}")));
    }
}

#[test]
fn use_no_install_warns_without_network_and_preserves_manual_auto_install() {
    let f = Fixture::new();
    for v in ["0.7.0", "0.8.0", "0.9.0"] {
        f.add_release(v, false, false);
    }
    f.write_releases_json(r#"[{"tag_name":"v0.9.0"},{"tag_name":"v0.8.0"},{"tag_name":"v0.7.0"}]"#);
    f.ok(&["install", "0.8.0", "0.9.0"]);
    f.ok(&["alias", "missing-alias", "0.7.0"]);
    f.ok(&["alias", "latest-alias", "latest"]);

    let srv = MockServer::spawn(|_| (500, vec![], b"unexpected network request".to_vec()));
    let vf = f.work.join(".nsh_version");

    // Local exact and matching semver range succeed with zero network requests
    fs::write(&vf, "0.8.0\n").unwrap();
    let ok_exact = f
        .run_base(&["use", "--no-install"], &srv.url())
        .output()
        .unwrap();
    assert!(ok_exact.status.success());
    assert!(text(&ok_exact.stdout).contains("Using nsh v0.8.0"));
    assert!(text(&ok_exact.stderr).is_empty());

    fs::write(&vf, "^0.9\n").unwrap();
    let ok_range = f
        .run_base(&["use", "--no-install"], &srv.url())
        .output()
        .unwrap();
    assert!(ok_range.status.success());
    assert!(text(&ok_range.stdout).contains("Using nsh v0.9.0"));
    assert!(text(&ok_range.stderr).is_empty());

    // Uninstalled exact, latest, lts, unmatched range, and aliases to them warn on stderr and exit 0
    for (spec, expected_hint) in [
        ("0.7.0", "nshvm install 0.7.0"),
        ("latest", "nshvm install latest"),
        ("lts", "nshvm install lts"),
        ("^2.0", "nshvm install '^2.0'"),
        ("missing-alias", "nshvm install 0.7.0"),
        ("latest-alias", "nshvm install latest"),
    ] {
        fs::write(&vf, format!("{spec}\n")).unwrap();
        let out = f
            .run_base(&["use", "--no-install"], &srv.url())
            .output()
            .unwrap();
        let stdout = text(&out.stdout);
        let stderr = text(&out.stderr);
        assert!(out.status.success(), "{spec}: {stderr}");
        assert!(stdout.is_empty(), "{spec}: unexpected stdout: {stdout}");
        assert!(
            stderr.contains("warning:")
                && stderr.contains(expected_hint)
                && stderr.contains("nshvm use"),
            "{spec}: unexpected stderr: {stderr}"
        );
    }

    assert!(
        srv.requests().is_empty(),
        "expected zero network requests, got: {:?}",
        srv.requests()
    );
    assert!(!f.data.join("versions/0.7.0").exists());

    // Manual `nshvm use` (without --no-install) still auto-installs missing versions
    fs::write(&vf, "0.7.0\n").unwrap();
    let auto = f.ok(&["use"]);
    assert!(auto.contains("Installed nsh v0.7.0") && auto.contains("Using nsh v0.7.0"));
    assert!(f.data.join("versions/0.7.0").exists());
}
