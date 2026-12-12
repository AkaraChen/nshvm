mod common;

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use common::{spawn_release_server, text, Fixture, MockServer};
use flate2::{write::GzEncoder, Compression};
use nshvm::archive::{ensure_executable, fetch_and_unpack, parse_sha256, AssetStream};
use nshvm::config::Config;
use nshvm::net::HttpClient;
use nshvm::paths::{same_target, update_symlink, Paths};
use nshvm::release::ReleaseSource;
use nshvm::self_update;
use nshvm::shell::{
    configure_rc, remove_rc_block, render_rc_block, upsert_rc_block, Shell, BLOCK_END, BLOCK_START,
};
use nshvm::version::{resolve_version_spec, Version, VersionSource, VersionSpec};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn sha256_bytes(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

fn make_zip_bytes(entries: &[(&str, &[u8], Option<u32>)]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        for &(name, data, mode) in entries {
            let mut opts = zip::write::SimpleFileOptions::default();
            if let Some(m) = mode {
                opts = opts.unix_permissions(m);
            }
            z.start_file(name, opts).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
    }
    buf.into_inner()
}

fn make_zip_with_symlink(name: &str, target: &str) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        z.add_symlink(name, target, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.finish().unwrap();
    }
    buf.into_inner()
}

fn make_tar_gz_bytes(entries: &[(&str, &[u8], tar::EntryType, Option<&str>)]) -> Vec<u8> {
    let gz = GzEncoder::new(Vec::new(), Compression::default());
    let mut tar = tar::Builder::new(gz);
    for &(path, data, etype, link_name) in entries {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(etype);
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        // Write raw path bytes into header so unsafe paths like "../escape" or "/abs"
        // are not blocked by tar::Builder::append_data's own validation.
        {
            let raw = h.as_gnu_mut().unwrap();
            let pbytes = path.as_bytes();
            raw.name[..pbytes.len()].copy_from_slice(pbytes);
            if let Some(link) = link_name {
                let lbytes = link.as_bytes();
                raw.linkname[..lbytes.len()].copy_from_slice(lbytes);
            }
        }
        h.set_cksum();
        tar.append(&h, data).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn open_from_memory<'a>(
    asset: &'a str,
    bytes: &'a [u8],
) -> impl Fn(&str) -> nshvm::Result<AssetStream> + 'a {
    let sha = format!("{}  {asset}\n", sha256_bytes(bytes));
    move |file: &str| {
        if file == format!("{asset}.sha256") {
            let b = sha.clone().into_bytes();
            let len = b.len() as u64;
            Ok(AssetStream {
                reader: Box::new(Cursor::new(b)),
                len: Some(len),
            })
        } else if file == asset {
            let b = bytes.to_vec();
            let len = b.len() as u64;
            Ok(AssetStream {
                reader: Box::new(Cursor::new(b)),
                len: Some(len),
            })
        } else {
            anyhow::bail!("unexpected asset request: {file}")
        }
    }
}

#[test]
fn zip_unpack_flat_nested_and_unix_permissions() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path().join("work");

    // 1. Flat .zip with nsh.exe (no Unix mode bits)
    let flat_zip = make_zip_bytes(&[("nsh.exe", b"fake-win-bin", None)]);
    let staged = fetch_and_unpack(
        open_from_memory("nsh-windows-x86_64.zip", &flat_zip),
        None,
        "nsh-windows-x86_64.zip",
        &work,
        ".tmp-flat-",
        None,
    )
    .unwrap();
    let bin = staged.locate_binary("nsh.exe").unwrap();
    assert_eq!(fs::read(&bin).unwrap(), b"fake-win-bin");

    // 2. Nested nsh/bin/nsh(.exe) .zip with non-executable Unix mode 0o644
    let nested_name = if cfg!(windows) { "nsh.exe" } else { "nsh" };
    let script = b"#!/bin/sh\necho zip-nested-ok\n";
    let nested_zip = make_zip_bytes(&[
        ("nsh/README.md", b"readme\n", Some(0o644)),
        (&format!("nsh/bin/{nested_name}"), script, Some(0o644)),
    ]);
    let staged_nested = fetch_and_unpack(
        open_from_memory("nsh-test.zip", &nested_zip),
        None,
        "nsh-test.zip",
        &work,
        ".tmp-nested-",
        None,
    )
    .unwrap();
    let nested_bin = staged_nested.locate_binary(nested_name).unwrap();
    assert!(nested_bin.ends_with(Path::new("bin").join(nested_name)));
    ensure_executable(&nested_bin).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&nested_bin).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        let out = Command::new(&nested_bin).output().unwrap();
        assert!(out.status.success());
        assert_eq!(text(&out.stdout), "zip-nested-ok");
    }

    // 3. parse_sha256 with UTF-8 BOM, CRLF, and uppercase hex
    let raw_hex = "A".repeat(64);
    let parsed = parse_sha256(&format!("\u{FEFF}{raw_hex}  nsh-windows-x86_64.zip\r\n")).unwrap();
    assert_eq!(parsed, "a".repeat(64));
}

#[test]
fn archive_path_traversal_tar_slip_zip_slip_and_malicious_symlinks() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path().join("work");
    let outside_marker = tmp.path().join("escape.txt");

    // Tar Slip cases: "../escape.txt", "/tmp/abs_escape.txt", symlink -> /etc/passwd, hardlink
    let tar_cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "tar-parent-dir",
            make_tar_gz_bytes(&[("../escape.txt", b"evil", tar::EntryType::Regular, None)]),
        ),
        (
            "tar-absolute",
            make_tar_gz_bytes(&[(
                "/tmp/nshvm_abs_escape.txt",
                b"evil",
                tar::EntryType::Regular,
                None,
            )]),
        ),
        (
            "tar-symlink-abs",
            make_tar_gz_bytes(&[(
                "nsh/evil_link",
                b"",
                tar::EntryType::Symlink,
                Some("/etc/passwd"),
            )]),
        ),
        (
            "tar-symlink-rel",
            make_tar_gz_bytes(&[(
                "nsh/evil_link",
                b"",
                tar::EntryType::Symlink,
                Some("../../escape.txt"),
            )]),
        ),
        (
            "tar-hardlink",
            make_tar_gz_bytes(&[(
                "nsh/evil_hard",
                b"",
                tar::EntryType::Link,
                Some("../../escape.txt"),
            )]),
        ),
    ];

    for (label, bytes) in tar_cases {
        let asset = "nsh-linux-x86_64.tar.gz";
        let err = fetch_and_unpack(
            open_from_memory(asset, &bytes),
            None,
            asset,
            &work,
            ".tmp-slip-",
            None,
        )
        .err()
        .unwrap_or_else(|| panic!("{label} should have been rejected"));
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unsafe") || msg.contains("unsupported") || msg.contains("unpack"),
            "{label}: unexpected error: {msg}"
        );
        assert!(!outside_marker.exists(), "{label}: escaped archive!");
        assert!(
            fs::read_dir(&work).unwrap().next().is_none(),
            "{label}: left temporary files in work dir"
        );
    }

    // Zip Slip cases: "../escape.txt", "..\\escape.txt", "/abs/escape.txt", Unix symlink entry
    let zip_cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "zip-parent-dir",
            make_zip_bytes(&[("../escape.txt", b"evil", None)]),
        ),
        (
            "zip-backslash-parent",
            make_zip_bytes(&[("..\\escape.txt", b"evil", None)]),
        ),
        (
            "zip-absolute",
            make_zip_bytes(&[("/abs/escape.txt", b"evil", None)]),
        ),
        (
            "zip-symlink",
            make_zip_with_symlink("nsh/evil_link", "/etc/passwd"),
        ),
    ];

    for (label, bytes) in zip_cases {
        let asset = "nsh-windows-x86_64.zip";
        let err = fetch_and_unpack(
            open_from_memory(asset, &bytes),
            None,
            asset,
            &work,
            ".tmp-zslip-",
            None,
        )
        .err()
        .unwrap_or_else(|| panic!("{label} should have been rejected"));
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unsafe") || msg.contains("unsupported") || msg.contains("extract"),
            "{label}: unexpected error: {msg}"
        );
        assert!(!outside_marker.exists(), "{label}: escaped archive!");
        assert!(
            fs::read_dir(&work).unwrap().next().is_none(),
            "{label}: left temporary files in work dir"
        );
    }
}

#[test]
fn special_chars_in_data_config_home_and_cwd() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("space dir 'quote' 测试");
    let home = root.join("home '用户'");
    let data = root.join("data 目录's");
    let config = root.join("config '配置'");
    let releases = root.join("releases 源");
    let work = root.join("work '项目' 中文/sub");
    for d in [&home, &work, &releases] {
        fs::create_dir_all(d).unwrap();
    }
    common::write_release(&releases, "nsh", "0.9.0", false, false);
    fs::write(releases.join("releases.json"), r#"[{"tag_name":"v0.9.0"}]"#).unwrap();

    let run = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nshvm"));
        cmd.env_clear()
            .args(args)
            .current_dir(&work)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("NSHVM_DATA_DIR", &data)
            .env("NSHVM_CONFIG_DIR", &config)
            .env("NSHVM_RELEASES_BASE", &releases);
        for key in [
            "PATH",
            "SYSTEMROOT",
            "SystemRoot",
            "TEMP",
            "TMP",
            "WINDIR",
            "ComSpec",
            "COMSPEC",
            "PATHEXT",
        ] {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            text(&out.stderr)
        );
        text(&out.stdout)
    };

    assert!(run(&["install", "0.9.0"]).contains("v0.9.0"));
    assert_eq!(run(&["list"]), "v0.9.0");
    assert!(run(&["default", "0.9.0"]).contains("v0.9.0"));
    fs::write(work.join(".nsh_version"), "0.9.0\n").unwrap();
    assert!(run(&["use"]).contains("Using nsh v0.9.0"));
    assert!(run(&["current"]).contains("v0.9.0"));
    for sh in ["bash", "zsh", "fish", "powershell"] {
        let env_out = run(&["env", "--shell", sh, "--use-on-cd"]);
        assert!(env_out.contains("NSHVM_MULTISHELL_PATH"), "{sh}: {env_out}");
    }
    assert!(run(&["init", "--shell", "bash"]).contains("Configured"));
    assert!(home.join(".bashrc").is_file());
    assert!(run(&["uninstall", "0.9.0"]).contains("Uninstalled nsh v0.9.0"));
}

#[test]
fn update_symlink_creates_updates_and_silent_if_unchanged() {
    let tmp = TempDir::new().unwrap();
    let dir_a = tmp.path().join("target a 测试");
    let dir_b = tmp.path().join("target b 'quote'");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::write(dir_a.join("marker.txt"), "from-a").unwrap();
    fs::write(dir_b.join("marker.txt"), "from-b").unwrap();

    let link = tmp.path().join("links/active link");
    update_symlink(&link, &dir_a).unwrap();
    assert!(same_target(&link, &dir_a));
    assert!(!same_target(&link, &dir_b));
    assert_eq!(
        fs::read_to_string(link.join("marker.txt")).unwrap(),
        "from-a"
    );

    // Retarget existing symlink/junction (exercises Windows directory-link removal)
    update_symlink(&link, &dir_b).unwrap();
    assert!(same_target(&link, &dir_b));
    assert!(!same_target(&link, &dir_a));
    assert_eq!(
        fs::read_to_string(link.join("marker.txt")).unwrap(),
        "from-b"
    );

    // Verify `nshvm use --silent-if-unchanged` stays silent when NSHVM_MULTISHELL_PATH
    // already points to the target version (critical on Windows junctions returning \\?\ paths).
    let f = Fixture::new();
    f.add_release("0.9.0", false, false);
    f.ok(&["install", "0.9.0"]);
    let ms = f.data.join("multishells/test_ms");
    let first = f
        .cmd(&["use", "0.9.0", "--silent-if-unchanged"])
        .env("NSHVM_MULTISHELL_PATH", &ms)
        .output()
        .unwrap();
    assert!(first.status.success());
    assert!(text(&first.stdout).contains("Using nsh v0.9.0"));

    let second = f
        .cmd(&["use", "0.9.0", "--silent-if-unchanged"])
        .env("NSHVM_MULTISHELL_PATH", &ms)
        .output()
        .unwrap();
    assert!(second.status.success());
    assert!(
        text(&second.stdout).is_empty(),
        "expected empty output on unchanged version, got: {}",
        text(&second.stdout)
    );
}

#[test]
fn windows_nsh_exe_and_self_update_replace_and_rollback() {
    let tmp = TempDir::new().unwrap();
    let rel_root = tmp.path().join("win-releases");
    let dl_dir = rel_root.join("download/v2.0.0");
    fs::create_dir_all(&dl_dir).unwrap();

    let asset = self_update::asset_name_for("windows", "x86_64").unwrap();
    assert_eq!(asset, "nshvm-windows-x86_64.zip");
    let zip_bytes = make_zip_bytes(&[("nshvm/bin/nshvm.exe", b"new-windows-nshvm-2.0.0", None)]);
    let sha = sha256_bytes(&zip_bytes);
    fs::write(dl_dir.join(&asset), &zip_bytes).unwrap();
    fs::write(
        dl_dir.join(format!("{asset}.sha256")),
        format!("{sha}  {asset}\n"),
    )
    .unwrap();
    fs::write(rel_root.join("releases.json"), r#"[{"tag_name":"v2.0.0"}]"#).unwrap();

    let src = ReleaseSource::local_dir(rel_root.clone());
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let target_exe = bin_dir.join("nshvm.exe");
    fs::write(&target_exe, b"old-windows-nshvm-1.0.0").unwrap();

    // 1. Successful replacement using Windows nested zip
    let msg = self_update::run(
        &*src,
        Version::parse("1.0.0").unwrap(),
        &target_exe,
        "windows",
        "x86_64",
        false,
        None,
    )
    .unwrap();
    assert!(msg.contains("v1.0.0") && msg.contains("v2.0.0"));
    assert_eq!(fs::read(&target_exe).unwrap(), b"new-windows-nshvm-2.0.0");
    // No leftover temp dirs or backup files
    assert_eq!(fs::read_dir(&bin_dir).unwrap().count(), 1);

    // 2. SHA-256 mismatch leaves original binary untouched and cleans temp dir
    fs::write(
        dl_dir.join(format!("{asset}.sha256")),
        format!("{}  {asset}\n", "0".repeat(64)),
    )
    .unwrap();
    let err = self_update::run(
        &*src,
        Version::parse("1.0.0").unwrap(),
        &target_exe,
        "windows",
        "x86_64",
        false,
        None,
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("sha256 mismatch"));
    assert_eq!(fs::read(&target_exe).unwrap(), b"new-windows-nshvm-2.0.0");
    assert_eq!(fs::read_dir(&bin_dir).unwrap().count(), 1);

    // 3. Replacement failure (target path is a non-empty directory) fails cleanly with no temp dir left
    fs::write(
        dl_dir.join(format!("{asset}.sha256")),
        format!("{sha}  {asset}\n"),
    )
    .unwrap();
    let bad_dir_parent = tmp.path().join("bad-bin");
    let target_as_dir = bad_dir_parent.join("nshvm.exe");
    fs::create_dir_all(&target_as_dir).unwrap();
    fs::write(target_as_dir.join("keep"), b"keep").unwrap();
    let replace_err = self_update::run(
        &*src,
        Version::parse("1.0.0").unwrap(),
        &target_as_dir,
        "windows",
        "x86_64",
        false,
        None,
    );
    assert!(replace_err.is_err());
    assert!(target_as_dir.join("keep").is_file());
    assert!(fs::read_dir(&bad_dir_parent).unwrap().flatten().all(|e| !e
        .file_name()
        .to_string_lossy()
        .starts_with(".nshvm-update-")));
}

#[test]
fn crlf_and_utf8_bom_parsing_across_version_alias_and_config() {
    let f = Fixture::new();
    f.add_release("0.9.0", false, false);
    f.ok(&["install", "0.9.0"]);

    // .nsh_version with UTF-8 BOM + whitespace + CRLF
    fs::write(f.work.join(".nsh_version"), "\u{FEFF}  v0.9.0  \r\n").unwrap();
    assert!(f.ok(&["current"]).contains("v0.9.0"));

    // aliases and default with UTF-8 BOM + CRLF
    fs::create_dir_all(f.config.join("aliases")).unwrap();
    fs::write(f.config.join("default"), "\u{FEFF}0.9.0\r\n").unwrap();
    fs::write(f.config.join("aliases/prod"), "\u{FEFF}v0.9.0\r\n").unwrap();
    assert_eq!(f.ok(&["default"]), "v0.9.0");
    assert_eq!(f.ok(&["alias", "prod"]), "prod -> v0.9.0");
    assert_eq!(f.ok(&["list"]), "v0.9.0 (default, prod)");

    // config.toml with UTF-8 BOM + CRLF
    let cfg =
        Config::parse("\u{FEFF}token = \"ghp_bom_token\"\r\nproxy = \"http://127.0.0.1:7890\"\r\n")
            .unwrap();
    assert_eq!(cfg.token.as_deref(), Some("ghp_bom_token"));
    assert_eq!(cfg.proxy.as_deref(), Some("http://127.0.0.1:7890"));

    // End-to-end CLI with BOM config.toml
    fs::write(
        f.config.join("config.toml"),
        "\u{FEFF}token = \"bom_cli_tok\"\r\n",
    )
    .unwrap();
    let srv = MockServer::spawn(|req| {
        if req.auth.as_deref() == Some("Bearer bom_cli_tok") {
            (200, vec![], br#"[{"tag_name":"v0.9.0"}]"#.to_vec())
        } else {
            (401, vec![], vec![])
        }
    });
    let out = f.run_base(&["list-remote"], &srv.url()).output().unwrap();
    assert!(out.status.success() && text(&out.stdout) == "v0.9.0");
}

#[test]
fn powershell_env_init_and_cd_hook_parse_in_real_pwsh() {
    let tricky_path = PathBuf::from(if cfg!(windows) {
        r"C:\Users\test user\it's\$env\测试\ms"
    } else {
        "/tmp/test user/it's/$HOME/测试/ms"
    });
    let env_plain = Shell::PowerShell.env_script(&tricky_path, false);
    let env_cd = Shell::PowerShell.env_script(&tricky_path, true);
    let rc_block = render_rc_block(Shell::PowerShell, true);

    assert!(env_plain.contains("it''s"));
    assert!(env_cd.contains("Set-LocationWithNshvm"));
    assert!(env_cd.contains("nshvm use --silent-if-unchanged --no-install"));
    assert!(rc_block.contains("Invoke-Expression"));

    // Find real pwsh or Windows PowerShell
    let ps_bin = ["pwsh", "powershell"]
        .into_iter()
        .find(|bin| Command::new(bin).arg("-Version").output().is_ok());

    #[cfg(windows)]
    let ps_bin = ps_bin.expect("PowerShell must be available on Windows");
    #[cfg(not(windows))]
    let Some(ps_bin) = ps_bin
    else {
        return;
    };

    for (label, script) in [
        ("env_plain", &env_plain),
        ("env_cd", &env_cd),
        ("rc_block", &rc_block),
    ] {
        let out = Command::new(ps_bin)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$errors = $null; $tokens = $null; [void][System.Management.Automation.Language.Parser]::ParseInput($env:NSHVM_TEST_SCRIPT, [ref]$tokens, [ref]$errors); if ($errors.Count -gt 0) { $errors | ForEach-Object { Write-Error $_.Message }; exit 1 }",
            ])
            .env("NSHVM_TEST_SCRIPT", script)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "PowerShell parse error in {label}: {}",
            text(&out.stderr)
        );
    }

    // Actually execute env_cd in PowerShell and assert $env:NSHVM_MULTISHELL_PATH matches verbatim
    let exec_out = Command::new(ps_bin)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Invoke-Expression $env:NSHVM_TEST_SCRIPT; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Write-Output $env:NSHVM_MULTISHELL_PATH",
        ])
        .env("NSHVM_TEST_SCRIPT", &env_cd)
        .output()
        .unwrap();
    assert!(
        exec_out.status.success(),
        "PowerShell exec failed: {}",
        text(&exec_out.stderr)
    );
    assert_eq!(text(&exec_out.stdout), tricky_path.display().to_string());
}

#[test]
fn version_file_and_env_edge_cases() {
    let tmp = TempDir::new().unwrap();
    let deep = tmp.path().join("a/b/c/d");
    fs::create_dir_all(&deep).unwrap();
    let def = tmp.path().join("config/default");

    // Empty and whitespace-only .nsh_version files fail cleanly
    let vf = deep.join(".nsh_version");
    for bad in [
        "",
        "   \r\n  ",
        "0.8.0\n0.9.0",
        "^",
        ">=",
        ">=1.0.0, ",
        "1.2.3.4",
        "==1.0.0",
        "1..2",
    ] {
        fs::write(&vf, bad).unwrap();
        assert!(
            resolve_version_spec(None, &deep, &def).is_err(),
            "should reject {bad:?}"
        );
    }

    // Remove deep .nsh_version, place valid one 4 levels up with whitespace, v prefix, CRLF
    fs::remove_file(&vf).unwrap();
    let top_vf = tmp.path().join(".nsh_version");
    fs::write(&top_vf, "  v0.8.5 \r\n").unwrap();

    // Empty / whitespace NSH_VERSION falls through to upward .nsh_version
    assert_eq!(
        resolve_version_spec(Some("   "), &deep, &def).unwrap(),
        (
            VersionSpec::Exact(Version::parse("0.8.5").unwrap()),
            VersionSource::File(top_vf)
        )
    );

    // Non-empty NSH_VERSION overrides .nsh_version
    assert_eq!(
        resolve_version_spec(Some("v0.9.1"), &deep, &def).unwrap(),
        (
            VersionSpec::Exact(Version::parse("0.9.1").unwrap()),
            VersionSource::Env
        )
    );
}

#[test]
fn alias_cycles_dangling_invalid_names_and_uninstall_edges() {
    let f = Fixture::new();
    f.add_release("0.8.0", false, false);
    f.add_release("0.9.0", false, false);
    f.ok(&["install", "0.8.0", "0.9.0"]);

    // Self-cycle a -> a
    f.ok(&["alias", "a", "0.8.0"]);
    assert!(f.err(&["alias", "a", "a"]).contains("cyclic"));

    // Indirect cycle written directly to disk: x -> y -> x
    fs::create_dir_all(f.config.join("aliases")).unwrap();
    fs::write(f.config.join("aliases/x"), "y\n").unwrap();
    fs::write(f.config.join("aliases/y"), "x\n").unwrap();
    assert!(f.err(&["use", "x"]).contains("cyclic"));
    assert!(f.err(&["uninstall", "x"]).contains("cyclic"));

    // Dangling alias: work -> prod, then unalias prod
    f.ok(&["alias", "prod", "0.8.0"]);
    f.ok(&["alias", "work", "prod"]);
    f.ok(&["unalias", "prod"]);
    assert!(f.err(&["use", "work"]).contains("unknown alias 'prod'"));
    // `list` remains resilient even with cyclic & dangling aliases on disk
    assert!(f.ok(&["list"]).contains("v0.8.0"));

    // Invalid alias names: reserved words, path separators, traversal, digits/prefixes
    for bad in [
        "latest", "lts", "LATEST", "LTS", "foo/bar", "foo\\bar", "../x", "a..b", "foo.", "v1",
        "v0.9", "1abc", "-foo", "_foo",
    ] {
        assert!(
            f.err(&["alias", bad, "0.8.0"])
                .contains("invalid alias name")
                || !f.run(&["alias", bad, "0.8.0"]).status.success(),
            "alias name {bad:?} should be rejected"
        );
    }

    // Uninstall nonexistent version & non-exact keyword
    assert!(f.err(&["uninstall", "0.7.0"]).contains("not installed"));
    assert!(f.err(&["uninstall", "latest"]).contains("cannot uninstall"));
    assert!(f.err(&["uninstall", "lts"]).contains("cannot uninstall"));

    // Uninstall version that is set as default and aliased
    f.ok(&["default", "0.8.0"]);
    f.ok(&["alias", "stable", "0.8.0"]);
    assert!(f
        .ok(&["uninstall", "stable"])
        .contains("Uninstalled nsh v0.8.0"));
    assert_eq!(f.ok(&["list"]), "v0.9.0");
    assert!(f.ok(&["current"]).contains("not installed"));
}

#[test]
fn config_toml_syntax_error_empty_values_and_unknown_keys() {
    // Syntax error
    assert!(Config::parse("token = [unclosed").is_err());

    // Empty / whitespace values normalize to None; unknown keys ignored; github_token alias works
    let empty = Config::parse("token = \"   \"\nproxy = \"\"\nunknown = 123\n").unwrap();
    assert_eq!(empty.token, None);
    assert_eq!(empty.proxy, None);

    let aliased = Config::parse("github_token = \"ghp_alias_123\"\nextra = true\n").unwrap();
    assert_eq!(aliased.token.as_deref(), Some("ghp_alias_123"));

    // CLI surfaces config.toml syntax error clearly
    let f = Fixture::new();
    fs::create_dir_all(&f.config).unwrap();
    fs::write(f.config.join("config.toml"), "token = [broken\n").unwrap();
    let err = f.err(&["list"]);
    assert!(err.contains("config.toml"));
}

#[test]
fn fetch_releases_empty_all_prerelease_limit_zero_and_invalid_json() {
    // Empty list
    let f = Fixture::new();
    f.write_releases_json("[]");
    assert_eq!(f.ok(&["list-remote"]), "No remote versions found.");
    assert!(f
        .err(&["install", "--latest"])
        .contains("no valid releases"));

    // All prerelease / draft
    f.write_releases_json(
        r#"[{"tag_name":"v1.0.0-alpha.1","prerelease":true},{"tag_name":"v1.0.0","draft":true}]"#,
    );
    assert_eq!(f.ok(&["list-remote"]), "No remote versions found.");
    assert!(f.err(&["install", "lts"]).contains("no valid releases"));

    // limit = 0 makes zero HTTP requests
    let srv = MockServer::spawn(|_| (500, vec![], b"should not be called".to_vec()));
    let src = ReleaseSource::http(
        srv.url(),
        format!("{}/download", srv.url()),
        true,
        Arc::new(HttpClient::default()),
    );
    assert!(src.fetch_releases(0).unwrap().is_empty());
    assert!(srv.requests().is_empty());

    // Invalid JSON
    let bad_srv = MockServer::spawn(|_| (200, vec![], b"not valid json {{{".to_vec()));
    let bad_src = ReleaseSource::http(
        bad_srv.url(),
        format!("{}/download", bad_srv.url()),
        false,
        Arc::new(HttpClient::default()),
    );
    let err = format!("{:#}", bad_src.fetch_releases(10).unwrap_err());
    assert!(err.contains("releases JSON"), "err: {err}");
}

#[test]
fn http_status_404_500_plain_403_vs_rate_limit_and_gh_edge_cases() {
    let f = Fixture::new();
    let marker = f.work.join("gh_invoked");

    #[cfg(unix)]
    let marker_gh = f.write_fake_gh(
        "marker-gh",
        &format!("touch '{}'\necho should_not_be_used", marker.display()),
    );
    #[cfg(windows)]
    let marker_gh = f.write_fake_gh_cmd(
        "marker-gh",
        &format!(
            "echo called > \"{}\"\r\necho should_not_be_used",
            marker.display()
        ),
    );

    // HTTP 404, 500, and plain 403 (with remaining > 0 and non-rate-limit body) must NOT invoke gh
    for (status, hdrs, body) in [
        (404u16, vec![], b"Not Found".to_vec()),
        (500u16, vec![], b"Internal Server Error".to_vec()),
        (
            403u16,
            vec![("x-ratelimit-remaining".to_string(), "59".to_string())],
            br#"{"message":"Resource not accessible by integration"}"#.to_vec(),
        ),
    ] {
        let srv = MockServer::spawn(move |_| (status, hdrs.clone(), body.clone()));
        let out = f
            .run_base(&["list-remote"], &srv.url())
            .env("NSHVM_GH_BIN", &marker_gh)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            text(&out.stderr).contains(&format!("status code {status}")),
            "status {status}: {}",
            text(&out.stderr)
        );
        assert_eq!(srv.requests().len(), 1);
        assert!(
            !marker.exists(),
            "gh should not be invoked for HTTP {status}"
        );
    }

    // gh exits non-zero -> fails gracefully with rate-limit error, 1 HTTP request
    #[cfg(unix)]
    let fail_gh = f.write_fake_gh("fail-gh", "exit 1");
    #[cfg(windows)]
    let fail_gh = f.write_fake_gh_cmd("fail-gh", "exit /b 1");

    // gh outputs empty/whitespace -> fails gracefully with rate-limit error, 1 HTTP request
    #[cfg(unix)]
    let empty_gh = f.write_fake_gh("empty-gh", "echo '   '");
    #[cfg(windows)]
    let empty_gh = f.write_fake_gh_cmd("empty-gh", "echo.");

    for gh_bin in [&fail_gh, &empty_gh] {
        let srv = MockServer::spawn(|_| {
            (
                403,
                vec![("x-ratelimit-remaining".into(), "0".into())],
                br#"{"message":"API rate limit exceeded"}"#.to_vec(),
            )
        });
        let out = f
            .run_base(&["list-remote"], &srv.url())
            .env("NSHVM_GH_BIN", gh_bin)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("rate limit exceeded"));
        assert_eq!(srv.requests().len(), 1);
    }

    // gh returns token, retry still gets 403 -> stops after 2 requests (no infinite loop), never leaks token
    let secret = "gho_retry_still_403_secret_token";
    #[cfg(unix)]
    let tok_gh = f.write_fake_gh("tok-gh", &format!("echo {secret}"));
    #[cfg(windows)]
    let tok_gh = f.write_fake_gh_cmd("tok-gh", &format!("echo {secret}"));

    let srv = MockServer::spawn(|_| {
        (
            403,
            vec![("x-ratelimit-remaining".into(), "0".into())],
            br#"{"message":"API rate limit exceeded"}"#.to_vec(),
        )
    });
    let out = f
        .run_base(&["list-remote"], &srv.url())
        .env("NSHVM_GH_BIN", &tok_gh)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(srv.requests().len(), 2);
    assert!(!text(&out.stdout).contains(secret) && !text(&out.stderr).contains(secret));
}

#[test]
fn concurrent_install_dedup_alias_and_already_installed_isolation() {
    let f = Fixture::new();
    let srv = spawn_release_server(
        "nsh",
        &[("0.8.0", false), ("0.9.0", false), ("0.10.0", true)],
    );
    // Pre-install 0.8.0 and create alias pointing to it
    let pre = f
        .run_base(&["install", "0.8.0"], &srv.url())
        .output()
        .unwrap();
    assert!(pre.status.success());
    f.ok(&["alias", "prod", "0.8.0"]);

    // Install duplicate specs (0.8.0, v0.8.0, prod -> 0.8.0), new 0.9.0, and failing 0.10.0
    let out = f
        .run_base(
            &["install", "0.8.0", "v0.8.0", "prod", "0.9.0", "0.10.0"],
            &srv.url(),
        )
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    // Deduplicated to 3 targets: 0.8.0 (already installed), 0.9.0 (installed), 0.10.0 (failed)
    assert!(
        stderr.contains("1 of 3 version(s) failed"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("v0.8.0 is already installed"));
    assert!(stderr.contains("Installed nsh v0.9.0"));
    assert!(stderr.contains("Failed to install nsh v0.10.0"));
    assert!(f
        .data
        .join("versions/0.9.0")
        .join(Paths::bin_name())
        .is_file());
    assert!(!f.data.join("versions/0.10.0").exists());
    assert!(fs::read_dir(f.data.join("versions"))
        .unwrap()
        .flatten()
        .all(|e| !e.file_name().to_string_lossy().starts_with(".tmp-")));
}

#[test]
fn shell_escaping_all_four_shells_spaces_quotes_dollar_and_unicode() {
    let tricky = Path::new("/tmp/my dir/it's/$HOME/测试");
    let bash = Shell::Bash.env_script(tricky, false);
    let zsh = Shell::Zsh.env_script(tricky, false);
    let fish = Shell::Fish.env_script(tricky, false);
    let ps = Shell::PowerShell.env_script(tricky, false);

    assert!(bash.contains("'/tmp/my dir/it'\\''s/$HOME/测试'"));
    assert!(zsh.contains("'/tmp/my dir/it'\\''s/$HOME/测试'"));
    assert!(fish.contains("'/tmp/my dir/it\\'s/$HOME/测试'"));
    assert!(ps.contains("'/tmp/my dir/it''s/$HOME/测试'"));

    #[cfg(unix)]
    for (sh, flags, script) in [
        ("bash", &["-c"][..], &bash),
        ("zsh", &["-f", "-c"][..], &zsh),
    ] {
        if Command::new(sh).arg("--version").output().is_err() {
            continue;
        }
        let eval_script = format!("{script}\nprintf '%s' \"$NSHVM_MULTISHELL_PATH\"");
        let out = Command::new(sh)
            .args(flags)
            .arg(&eval_script)
            .output()
            .unwrap();
        assert!(out.status.success(), "{sh}: {}", text(&out.stderr));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            tricky.to_string_lossy(),
            "{sh} expanded or mangled path"
        );
    }
}

#[test]
fn rc_file_edge_cases_no_trailing_newline_empty_reversed_duplicate_markers_and_toggling() {
    let tmp = TempDir::new().unwrap();

    // 1. Empty file -> init -> toggle --use-on-cd -> toggle off -> uninstall -> empty string
    let empty_rc = tmp.path().join("empty.bashrc");
    fs::write(&empty_rc, "").unwrap();
    configure_rc(Shell::Bash, &empty_rc, false, false, false).unwrap();
    let s1 = fs::read_to_string(&empty_rc).unwrap();
    assert!(s1.contains(BLOCK_START) && !s1.contains("--use-on-cd"));

    configure_rc(Shell::Bash, &empty_rc, true, false, false).unwrap();
    let s2 = fs::read_to_string(&empty_rc).unwrap();
    assert!(s2.matches(BLOCK_START).count() == 1 && s2.contains("--use-on-cd"));

    configure_rc(Shell::Bash, &empty_rc, false, false, false).unwrap();
    let s3 = fs::read_to_string(&empty_rc).unwrap();
    assert!(s3.matches(BLOCK_START).count() == 1 && !s3.contains("--use-on-cd"));

    configure_rc(Shell::Bash, &empty_rc, false, false, true).unwrap();
    assert_eq!(fs::read_to_string(&empty_rc).unwrap(), "");

    // 2. File without trailing newline
    let no_nl_rc = tmp.path().join("no_nl.bashrc");
    fs::write(&no_nl_rc, "export FOO=bar").unwrap();
    configure_rc(Shell::Bash, &no_nl_rc, true, false, false).unwrap();
    let with_block = fs::read_to_string(&no_nl_rc).unwrap();
    assert!(with_block.starts_with("export FOO=bar\n\n"));
    configure_rc(Shell::Bash, &no_nl_rc, false, false, true).unwrap();
    assert_eq!(fs::read_to_string(&no_nl_rc).unwrap(), "export FOO=bar\n");

    // 3. Reversed, missing, and duplicate markers all rejected
    let block = render_rc_block(Shell::Bash, false);
    for malformed in [
        format!("{BLOCK_END}\n# middle\n{BLOCK_START}\n"),
        format!("{BLOCK_START}\nonly start\n"),
        format!("only end\n{BLOCK_END}\n"),
        format!("{BLOCK_START}\na\n{BLOCK_START}\nb\n{BLOCK_END}\n"),
        format!("{BLOCK_START}\na\n{BLOCK_END}\nb\n{BLOCK_END}\n"),
    ] {
        assert!(
            upsert_rc_block(&malformed, &block).is_err(),
            "upsert should reject: {malformed:?}"
        );
        assert!(
            remove_rc_block(&malformed).is_err(),
            "remove should reject: {malformed:?}"
        );
    }
}

#[test]
fn use_no_install_unreachable_base_zero_network_and_symlink_unchanged() {
    let f = Fixture::new();
    f.add_release("0.8.0", false, false);
    f.ok(&["install", "0.8.0"]);

    let ms = f.data.join("multishells/no_install_ms");
    let init = f
        .cmd(&["use", "0.8.0", "--silent-if-unchanged"])
        .env("NSHVM_MULTISHELL_PATH", &ms)
        .output()
        .unwrap();
    assert!(init.status.success());
    let installed_08 = f.data.join("versions/0.8.0");
    assert!(same_target(&ms, &installed_08));

    let vf = f.work.join(".nsh_version");
    for spec in ["0.7.0", "latest", "lts", "^2.0"] {
        fs::write(&vf, format!("{spec}\n")).unwrap();
        let out = f
            .run_base(
                &["use", "--silent-if-unchanged", "--no-install"],
                "http://127.0.0.1:1",
            )
            .env("NSHVM_MULTISHELL_PATH", &ms)
            .output()
            .unwrap();
        let stdout = text(&out.stdout);
        let stderr = text(&out.stderr);
        assert!(out.status.success(), "{spec}: {stderr}");
        assert!(stdout.is_empty(), "{spec}: stdout={stdout}");
        assert!(stderr.contains("warning:"), "{spec}: stderr={stderr}");
        assert!(
            same_target(&ms, &installed_08),
            "{spec}: multishell symlink should remain unchanged"
        );
    }
    assert!(!f.data.join("versions/0.7.0").exists());
}
