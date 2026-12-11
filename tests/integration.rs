use std::env::consts::{ARCH, OS};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;

use flate2::{write::GzEncoder, Compression};
use nshvm::net::HttpClient;
use nshvm::paths::Paths;
use nshvm::release::{asset_name_for, download_and_install, sha256_file, ReleaseSource};
use nshvm::self_update;
use nshvm::shell::{
    remove_rc_block, render_rc_block, upsert_rc_block, Shell, BLOCK_END, BLOCK_START,
};
use nshvm::version::{
    find_version_file, highest_matching, resolve_version, Version, VersionSource, VersionSpec,
};
use tempfile::TempDir;

struct Fixture {
    tmp: TempDir,
    home: PathBuf,
    data: PathBuf,
    config: PathBuf,
    releases: PathBuf,
    work: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path();
        let home = p.join("home");
        let work = p.join("work/sub");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        Self {
            home,
            data: p.join("data"),
            config: p.join("config"),
            releases: p.join("releases"),
            work,
            tmp,
        }
    }

    fn cmd(&self, args: &[&str], env_ver: Option<&str>) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nshvm"));
        cmd.args(args)
            .current_dir(&self.work)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("NSHVM_DATA_DIR", &self.data)
            .env("NSHVM_CONFIG_DIR", &self.config)
            .env("NSHVM_RELEASES_BASE", &self.releases)
            .env_remove("NSH_VERSION")
            .env_remove("NSHVM_MULTISHELL_PATH")
            .env_remove("ZDOTDIR")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("SHELL")
            .env_remove("PSModulePath");
        if let Some(v) = env_ver {
            cmd.env("NSH_VERSION", v);
        }
        cmd
    }

    fn run(&self, args: &[&str], env_ver: Option<&str>) -> Output {
        self.cmd(args, env_ver).output().unwrap()
    }
}

fn write_fake_release(base: &Path, ver: &str, bad_sha: bool) -> (String, String) {
    let dl = base.join("download").join(format!("v{ver}"));
    fs::create_dir_all(&dl).unwrap();
    let asset = asset_name_for(OS, ARCH).unwrap();
    let archive = dl.join(&asset);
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
    let actual = sha256_file(&archive).unwrap();
    let expected = if bad_sha {
        "0".repeat(64)
    } else {
        actual.clone()
    };
    fs::write(
        dl.join(format!("{asset}.sha256")),
        format!("{expected}  {asset}\n"),
    )
    .unwrap();
    (expected, actual)
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().to_string()
}

#[test]
fn version_parse_and_compare() {
    let v09 = Version::parse("0.9.0").unwrap();
    assert_eq!(v09, Version::parse("  v0.9.0\n").unwrap());
    assert_eq!(v09.to_string(), "0.9.0");
    assert!(v09 < Version::parse("v0.10.0").unwrap());
    assert!(Version::parse("0.10.0").unwrap() < Version::parse("1.0.0").unwrap());
    for bad in [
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
    ] {
        assert!(Version::parse(bad).is_err(), "expected '{bad}' to fail");
    }
}

#[test]
fn find_nsh_version_upward_nearest_wins() {
    let tmp = TempDir::new().unwrap();
    let nested = tmp.path().join("a/b/c");
    fs::create_dir_all(&nested).unwrap();
    fs::write(tmp.path().join(".nsh_version"), "0.8.0\n").unwrap();
    assert_eq!(
        find_version_file(&nested),
        Some(tmp.path().join(".nsh_version"))
    );
    let nearer = tmp.path().join("a/b/.nsh_version");
    fs::write(&nearer, "v0.9.0\n").unwrap();
    assert_eq!(find_version_file(&nested), Some(nearer));
}

#[test]
fn resolve_version_three_tier_priority_and_missing_hint() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj/sub");
    let def = tmp.path().join("config/default");
    fs::create_dir_all(&proj).unwrap();

    let err = resolve_version(None, &proj, &def).unwrap_err();
    assert!(err.contains("NSH_VERSION") && err.contains(".nsh_version") && err.contains("default"));

    fs::create_dir_all(def.parent().unwrap()).unwrap();
    fs::write(&def, "0.7.0\n").unwrap();
    let (v, s) = resolve_version(None, &proj, &def).unwrap();
    assert_eq!(
        (v, s),
        (
            Version::parse("0.7.0").unwrap(),
            VersionSource::Default(def.clone())
        )
    );

    let vf = tmp.path().join("proj/.nsh_version");
    fs::write(&vf, "v0.8.0\n").unwrap();
    let (v, s) = resolve_version(None, &proj, &def).unwrap();
    assert_eq!(
        (v, s),
        (Version::parse("0.8.0").unwrap(), VersionSource::File(vf))
    );

    let (v, s) = resolve_version(Some("v0.9.0"), &proj, &def).unwrap();
    assert_eq!(
        (v, s),
        (Version::parse("0.9.0").unwrap(), VersionSource::Env)
    );
}

#[test]
fn asset_name_mapping_all_platforms() {
    for (os, arch, want) in [
        ("macos", "x86_64", "nsh-macos-x86_64.tar.gz"),
        ("macos", "aarch64", "nsh-macos-arm64.tar.gz"),
        ("linux", "x86_64", "nsh-linux-x86_64.tar.gz"),
        ("linux", "aarch64", "nsh-linux-arm64.tar.gz"),
        ("windows", "x86_64", "nsh-windows-x86_64.zip"),
        ("windows", "aarch64", "nsh-windows-arm64.zip"),
    ] {
        assert_eq!(asset_name_for(os, arch).unwrap(), want);
    }
    assert!(asset_name_for("freebsd", "x86_64").is_err());
    assert!(asset_name_for("linux", "riscv64").is_err());
}

#[test]
fn sha256_mismatch_rejects_install_and_cleans_temp() {
    let f = Fixture::new();
    let paths = Paths {
        data_dir: f.data.clone(),
        config_dir: f.config.clone(),
    };
    let (expected, actual) = write_fake_release(&f.releases, "0.9.0", true);
    let ver = Version::parse("0.9.0").unwrap();
    let src = ReleaseSource::LocalDir(f.releases);
    let err = download_and_install(&src, &ver, &paths, OS, ARCH).unwrap_err();
    assert!(
        err.contains(&expected) && err.contains(&actual),
        "err: {err}"
    );
    assert!(!paths.version_dir(&ver).exists());
    assert!(fs::read_dir(paths.versions_dir()).unwrap().next().is_none());
}

#[test]
fn offline_e2e_install_list_use_current_default_uninstall() {
    let f = Fixture::new();
    write_fake_release(&f.releases, "0.8.0", false);
    write_fake_release(&f.releases, "0.9.0", false);
    fs::write(
        f.releases.join("releases.json"),
        r#"[{"tag_name":"v0.9.0"},{"tag_name":"v0.8.0"},{"tag_name":"v0.7.0","draft":true}]"#,
    )
    .unwrap();

    let out = f.run(&["list-remote", "--limit", "2"], None);
    assert!(out.status.success() && text(&out.stdout) == "v0.9.0\nv0.8.0");
    assert!(f.run(&["install", "v0.8.0"], None).status.success());
    assert!(f.run(&["install", "--latest"], None).status.success());
    assert_eq!(text(&f.run(&["list"], None).stdout), "v0.8.0\nv0.9.0");

    assert!(f.run(&["default", "0.8.0"], None).status.success());
    fs::write(f.tmp.path().join("work/.nsh_version"), "v0.9.0\n").unwrap();

    let use_out = f.run(&["use"], None);
    assert!(use_out.status.success());
    assert!(text(&use_out.stdout).contains(&f.data.join("versions/0.9.0").display().to_string()));
    assert!(text(&f.run(&["current"], None).stdout).contains("v0.9.0"));

    let missing = f.run(&["use", "0.7.0"], None);
    assert!(!missing.status.success());
    let err = text(&missing.stderr);
    assert!(err.contains("v0.8.0") && err.contains("v0.9.0"));
    assert!(!f.data.join("versions/0.7.0").exists());

    assert!(f.run(&["uninstall", "0.8.0"], None).status.success());
    assert_eq!(text(&f.run(&["list"], None).stdout), "v0.9.0");
}

fn write_nested_release(base: &Path, ver: &str) {
    let dl = base.join("download").join(format!("v{ver}"));
    fs::create_dir_all(&dl).unwrap();
    let asset = asset_name_for(OS, ARCH).unwrap();
    let archive = dl.join(&asset);
    if asset.ends_with(".tar.gz") {
        let gz = GzEncoder::new(File::create(&archive).unwrap(), Compression::default());
        let mut tar = tar::Builder::new(gz);

        let readme = b"nsh release\n";
        let mut rhdr = tar::Header::new_gnu();
        rhdr.set_size(readme.len() as u64);
        rhdr.set_mode(0o644);
        rhdr.set_cksum();
        tar.append_data(&mut rhdr, "nsh/README.md", &readme[..])
            .unwrap();

        let body = format!("#!/bin/sh\necho nsh {ver}\n");
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(body.len() as u64);
        // Non-executable mode verifies install applies chmod +x.
        hdr.set_mode(0o644);
        hdr.set_cksum();
        tar.append_data(&mut hdr, "nsh/bin/nsh", body.as_bytes())
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap();
    } else {
        let mut z = zip::ZipWriter::new(File::create(&archive).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        z.start_file("nsh/README.md", opts).unwrap();
        z.write_all(b"nsh release\n").unwrap();
        z.start_file("nsh/bin/nsh.exe", opts).unwrap();
        z.write_all(format!("fake {ver}").as_bytes()).unwrap();
        z.finish().unwrap();
    }
    let sha = sha256_file(&archive).unwrap();
    fs::write(
        dl.join(format!("{asset}.sha256")),
        format!("{sha}  {asset}\n"),
    )
    .unwrap();
}

fn spawn_mock_github_releases(
    items: Vec<String>,
) -> (String, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let rec = Arc::clone(&recorded);

    let handle = thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            {
                let mut reader = BufReader::new(&stream);
                let _ = reader.read_line(&mut line);
            }
            let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
            if path == "/__shutdown" {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                break;
            }
            rec.lock().unwrap().push(path.clone());

            let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
            let mut per_page = 30usize;
            let mut page = 1usize;
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    if k == "per_page" {
                        per_page = v.parse().unwrap_or(per_page);
                    } else if k == "page" {
                        page = v.parse().unwrap_or(page);
                    }
                }
            }
            let start = page.saturating_sub(1).saturating_mul(per_page);
            let slice = if start >= items.len() {
                &[][..]
            } else {
                &items[start..(start + per_page).min(items.len())]
            };
            let body = format!("[{}]", slice.join(","));
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });

    (addr.to_string(), recorded, handle)
}

fn shutdown_mock(addr: &str, handle: thread::JoinHandle<()>) {
    if let Ok(mut s) = TcpStream::connect(addr) {
        let _ = s.write_all(b"GET /__shutdown HTTP/1.1\r\nHost: localhost\r\n\r\n");
    }
    handle.join().unwrap();
}

#[test]
fn list_remote_filters_leading_prerelease_and_draft_across_pages() {
    // 30 leading prerelease/draft entries fill page 1 completely, forcing cross-page pagination.
    let mut items: Vec<String> = (0..25)
        .map(|i| format!(r#"{{"tag_name":"nightly-{i}","prerelease":true}}"#))
        .collect();
    for i in 0..5 {
        items.push(format!(r#"{{"tag_name":"v0.9.{i}","draft":true}}"#));
    }
    items.push(r#"{"tag_name":"v0.9.0"}"#.into());
    items.push(r#"{"tag_name":"nightly","prerelease":true}"#.into());
    items.push(r#"{"tag_name":"v0.8.1"}"#.into());
    items.push(r#"{"tag_name":"v0.8.0"}"#.into());
    items.push(r#"{"tag_name":"v0.7.0"}"#.into());

    let (addr, recorded, handle) = spawn_mock_github_releases(items);
    let src = ReleaseSource::http(
        format!("http://{addr}"),
        format!("http://{addr}/download"),
        true,
        Arc::new(HttpClient::default()),
    );

    assert_eq!(src.fetch_releases(0).unwrap(), vec![]);
    assert!(recorded.lock().unwrap().is_empty());

    let one = src.fetch_releases(1).unwrap();
    assert_eq!(one, vec![Version::parse("0.9.0").unwrap()]);
    {
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2, "expected 2 paginated requests, got {reqs:?}");
        assert!(reqs[0].contains("per_page=30") && reqs[0].contains("page=1"));
        assert!(reqs[1].contains("per_page=30") && reqs[1].contains("page=2"));
    }

    let three = src.fetch_releases(3).unwrap();
    assert_eq!(
        three,
        vec![
            Version::parse("0.9.0").unwrap(),
            Version::parse("0.8.1").unwrap(),
            Version::parse("0.8.0").unwrap(),
        ]
    );
    shutdown_mock(&addr, handle);

    // Single-page over-fetch: leading nightly prerelease + draft before stable releases.
    let single_page_items = vec![
        r#"{"tag_name":"nightly","prerelease":true}"#.into(),
        r#"{"tag_name":"v0.9.1","draft":true}"#.into(),
        r#"{"tag_name":"v0.9.0"}"#.into(),
        r#"{"tag_name":"v0.8.1"}"#.into(),
        r#"{"tag_name":"v0.8.0"}"#.into(),
    ];
    let (addr2, recorded2, handle2) = spawn_mock_github_releases(single_page_items);
    let src2 = ReleaseSource::http(
        format!("http://{addr2}"),
        format!("http://{addr2}/download"),
        true,
        Arc::new(HttpClient::default()),
    );
    assert_eq!(
        src2.fetch_releases(1).unwrap(),
        vec![Version::parse("0.9.0").unwrap()]
    );
    assert_eq!(recorded2.lock().unwrap().len(), 1);
    shutdown_mock(&addr2, handle2);

    // CLI offline LocalDir test with leading prerelease/draft entries.
    let f = Fixture::new();
    fs::create_dir_all(&f.releases).unwrap();
    fs::write(
        f.releases.join("releases.json"),
        r#"[
            {"tag_name":"nightly","prerelease":true},
            {"tag_name":"v0.9.1","draft":true},
            {"tag_name":"v0.9.0"},
            {"tag_name":"v0.8.1"},
            {"tag_name":"v0.8.0"},
            {"tag_name":"v0.7.0"}
        ]"#,
    )
    .unwrap();
    let out1 = f.run(&["list-remote", "--limit", "1"], None);
    assert!(out1.status.success());
    assert_eq!(text(&out1.stdout), "v0.9.0");
    let out3 = f.run(&["list-remote", "--limit", "3"], None);
    assert!(out3.status.success());
    assert_eq!(text(&out3.stdout), "v0.9.0\nv0.8.1\nv0.8.0");
}

#[test]
fn nested_archive_nsh_bin_nsh_installs_and_runs() {
    let f = Fixture::new();
    write_nested_release(&f.releases, "0.9.0");

    let inst = f.run(&["install", "0.9.0"], None);
    assert!(inst.status.success(), "stderr: {}", text(&inst.stderr));

    let expected_bin_dir = f.data.join("versions/0.9.0/bin");
    assert!(expected_bin_dir.join(Paths::bin_name()).is_file());
    assert!(text(&inst.stdout).contains(&expected_bin_dir.display().to_string()));

    let use_out = f.run(&["use", "0.9.0"], None);
    assert!(use_out.status.success());
    assert!(text(&use_out.stdout).contains(&expected_bin_dir.display().to_string()));
    assert_eq!(text(&f.run(&["list"], None).stdout), "v0.9.0");

    #[cfg(unix)]
    {
        let run_out = Command::new(expected_bin_dir.join(Paths::bin_name()))
            .output()
            .unwrap();
        assert!(run_out.status.success());
        assert_eq!(text(&run_out.stdout), "nsh 0.9.0");
    }
}

fn write_fake_self_update_release(
    base: &Path,
    ver: &str,
    bad_sha: bool,
    nested: bool,
) -> (String, String) {
    let dl = base.join("download").join(format!("v{ver}"));
    fs::create_dir_all(&dl).unwrap();
    let asset = self_update::asset_name_for(OS, ARCH).unwrap();
    let archive = dl.join(&asset);
    let bin_name = self_update::bin_name_for(OS);
    let archive_path = if nested {
        format!("nshvm-{ver}/bin/{bin_name}")
    } else {
        bin_name.to_string()
    };

    if asset.ends_with(".tar.gz") {
        let gz = GzEncoder::new(File::create(&archive).unwrap(), Compression::default());
        let mut tar = tar::Builder::new(gz);
        let body = format!("#!/bin/sh\necho nshvm {ver}\n");
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(body.len() as u64);
        hdr.set_mode(0o644);
        hdr.set_cksum();
        tar.append_data(&mut hdr, &archive_path, body.as_bytes())
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap();
    } else {
        let mut z = zip::ZipWriter::new(File::create(&archive).unwrap());
        z.start_file(&archive_path, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(format!("fake nshvm {ver}").as_bytes()).unwrap();
        z.finish().unwrap();
    }

    let actual = sha256_file(&archive).unwrap();
    let expected = if bad_sha {
        "0".repeat(64)
    } else {
        actual.clone()
    };
    fs::write(
        dl.join(format!("{asset}.sha256")),
        format!("{expected}  {asset}\n"),
    )
    .unwrap();
    (expected, actual)
}

fn run_self_update(f: &Fixture, self_releases: &Path, target_exe: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nshvm"));
    cmd.arg("self-update")
        .args(args)
        .current_dir(&f.work)
        .env("NSHVM_DATA_DIR", &f.data)
        .env("NSHVM_CONFIG_DIR", &f.config)
        .env("NSHVM_SELF_UPDATE_BASE", self_releases)
        .env("NSHVM_SELF_UPDATE_TARGET", target_exe)
        .env_remove("NSH_VERSION");
    cmd.output().unwrap()
}

#[test]
fn self_update_asset_name_mapping_all_platforms() {
    for (os, arch, want) in [
        ("macos", "x86_64", "nshvm-macos-x86_64.tar.gz"),
        ("macos", "aarch64", "nshvm-macos-arm64.tar.gz"),
        ("linux", "x86_64", "nshvm-linux-x86_64.tar.gz"),
        ("linux", "aarch64", "nshvm-linux-arm64.tar.gz"),
        ("windows", "x86_64", "nshvm-windows-x86_64.zip"),
        ("windows", "aarch64", "nshvm-windows-arm64.zip"),
    ] {
        assert_eq!(self_update::asset_name_for(os, arch).unwrap(), want);
    }
    assert!(self_update::asset_name_for("freebsd", "x86_64").is_err());
    assert!(self_update::asset_name_for("linux", "riscv64").is_err());
}

#[test]
fn self_update_already_up_to_date_does_not_modify_binary() {
    let f = Fixture::new();
    let self_releases = f.tmp.path().join("self-releases");
    fs::create_dir_all(&self_releases).unwrap();
    let current = env!("CARGO_PKG_VERSION");
    fs::write(
        self_releases.join("releases.json"),
        format!(r#"[{{"tag_name":"v{current}"}}]"#),
    )
    .unwrap();

    let bin_dir = f.tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let target_exe = bin_dir.join(self_update::bin_name_for(OS));
    let original = b"#!/bin/sh\necho original nshvm\n";
    fs::write(&target_exe, original).unwrap();

    let check_out = run_self_update(&f, &self_releases, &target_exe, &["--check"]);
    assert!(
        check_out.status.success(),
        "stderr: {}",
        text(&check_out.stderr)
    );
    assert!(text(&check_out.stdout).contains("already up to date"));
    assert_eq!(fs::read(&target_exe).unwrap(), original);

    let update_out = run_self_update(&f, &self_releases, &target_exe, &[]);
    assert!(
        update_out.status.success(),
        "stderr: {}",
        text(&update_out.stderr)
    );
    assert!(text(&update_out.stdout).contains("already up to date"));
    assert_eq!(fs::read(&target_exe).unwrap(), original);
}

#[test]
fn self_update_check_and_replace_target_binary_e2e() {
    let f = Fixture::new();
    let self_releases = f.tmp.path().join("self-releases");
    fs::create_dir_all(&self_releases).unwrap();
    write_fake_self_update_release(&self_releases, "9.0.0", false, false);
    write_fake_self_update_release(&self_releases, "9.1.0", false, true);
    fs::write(
        self_releases.join("releases.json"),
        r#"[{"tag_name":"v9.0.0"},{"tag_name":"v0.1.0"}]"#,
    )
    .unwrap();

    let bin_dir = f.tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let target_exe = bin_dir.join(self_update::bin_name_for(OS));
    let original = b"#!/bin/sh\necho old nshvm\n";
    fs::write(&target_exe, original).unwrap();

    // --check reports update available without touching target binary.
    let check_out = run_self_update(&f, &self_releases, &target_exe, &["--check"]);
    assert!(
        check_out.status.success(),
        "stderr: {}",
        text(&check_out.stderr)
    );
    let check_msg = text(&check_out.stdout);
    assert!(
        check_msg.contains("v9.0.0") && check_msg.contains("Update available"),
        "stdout: {check_msg}"
    );
    assert_eq!(fs::read(&target_exe).unwrap(), original);

    // Perform update to latest (v9.0.0).
    let update_out = run_self_update(&f, &self_releases, &target_exe, &[]);
    assert!(
        update_out.status.success(),
        "stderr: {}",
        text(&update_out.stderr)
    );
    assert!(text(&update_out.stdout).contains("v9.0.0"));

    let updated = fs::read_to_string(&target_exe).unwrap();
    assert!(updated.contains("nshvm 9.0.0"), "content: {updated}");

    #[cfg(unix)]
    {
        let run_out = Command::new(&target_exe).output().unwrap();
        assert!(run_out.status.success());
        assert_eq!(text(&run_out.stdout), "nshvm 9.0.0");
    }

    // Perform update to an explicit version (--version 9.1.0) packaged in nested bin/.
    let explicit_out = run_self_update(&f, &self_releases, &target_exe, &["--version", "9.1.0"]);
    assert!(
        explicit_out.status.success(),
        "stderr: {}",
        text(&explicit_out.stderr)
    );
    assert!(text(&explicit_out.stdout).contains("v9.1.0"));
    assert!(fs::read_to_string(&target_exe)
        .unwrap()
        .contains("nshvm 9.1.0"));

    // Temp staging directories are cleaned up, leaving only the target binary.
    let remaining: Vec<_> = fs::read_dir(&bin_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        remaining.len(),
        1,
        "unexpected files in bin_dir: {remaining:?}"
    );
}

#[test]
fn self_update_sha256_mismatch_rejects_and_preserves_original_binary() {
    let f = Fixture::new();
    let self_releases = f.tmp.path().join("self-releases");
    fs::create_dir_all(&self_releases).unwrap();
    let (expected, actual) = write_fake_self_update_release(&self_releases, "9.0.0", true, false);
    fs::write(
        self_releases.join("releases.json"),
        r#"[{"tag_name":"v9.0.0"}]"#,
    )
    .unwrap();

    let bin_dir = f.tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let target_exe = bin_dir.join(self_update::bin_name_for(OS));
    let original = b"#!/bin/sh\necho intact original nshvm\n";
    fs::write(&target_exe, original).unwrap();

    let out = run_self_update(&f, &self_releases, &target_exe, &[]);
    assert!(!out.status.success(), "expected failure on sha256 mismatch");
    let err = text(&out.stderr);
    assert!(
        err.contains("sha256 mismatch") && err.contains(&expected) && err.contains(&actual),
        "stderr: {err}"
    );

    // Original binary is completely untouched and temp dir is cleaned up.
    assert_eq!(fs::read(&target_exe).unwrap(), original);
    let remaining: Vec<_> = fs::read_dir(&bin_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        remaining.len(),
        1,
        "unexpected files in bin_dir: {remaining:?}"
    );
}

#[test]
fn env_script_output_all_shells_with_and_without_use_on_cd() {
    let f = Fixture::new();
    write_fake_release(&f.releases, "0.9.0", false);
    assert!(f.run(&["install", "0.9.0"], None).status.success());
    assert!(f.run(&["default", "0.9.0"], None).status.success());

    let multishells_prefix = f.data.join("multishells").display().to_string();

    // Bash without --use-on-cd
    let bash = f.run(&["env", "--shell", "bash"], None);
    assert!(bash.status.success(), "stderr: {}", text(&bash.stderr));
    let bash_out = text(&bash.stdout);
    assert!(bash_out.contains("export PATH='"));
    assert!(bash_out.contains(&multishells_prefix));
    assert!(bash_out.contains("export NSHVM_MULTISHELL_PATH='"));
    assert!(!bash_out.contains("__nshvm_use_on_cd"));
    assert!(!bash_out.contains("builtin cd"));

    // Bash with --use-on-cd
    let bash_cd = f.run(&["env", "--shell", "bash", "--use-on-cd"], None);
    assert!(bash_cd.status.success());
    let bash_cd_out = text(&bash_cd.stdout);
    assert!(bash_cd_out.contains("export PATH='"));
    assert!(bash_cd_out.contains("__nshvm_use_on_cd()"));
    assert!(bash_cd_out.contains("builtin cd \"$@\""));
    assert!(bash_cd_out.contains(".nsh_version"));
    assert!(bash_cd_out.contains("nshvm use --silent-if-unchanged"));

    // Zsh without --use-on-cd
    let zsh = f.run(&["env", "--shell", "zsh"], None);
    assert!(zsh.status.success());
    let zsh_out = text(&zsh.stdout);
    assert!(zsh_out.contains("export PATH='"));
    assert!(zsh_out.contains("export NSHVM_MULTISHELL_PATH='"));
    assert!(!zsh_out.contains("chpwd_functions"));

    // Zsh with --use-on-cd
    let zsh_cd = f.run(&["env", "--shell", "zsh", "--use-on-cd"], None);
    assert!(zsh_cd.status.success());
    let zsh_cd_out = text(&zsh_cd.stdout);
    assert!(zsh_cd_out.contains("_nshvm_autoload_hook()"));
    assert!(zsh_cd_out.contains("chpwd_functions+=(_nshvm_autoload_hook)"));
    assert!(zsh_cd_out.contains(".nsh_version"));
    assert!(zsh_cd_out.contains("nshvm use --silent-if-unchanged"));

    // Fish without --use-on-cd
    let fish = f.run(&["env", "--shell", "fish"], None);
    assert!(fish.status.success());
    let fish_out = text(&fish.stdout);
    assert!(fish_out.contains("set -gx PATH '"));
    assert!(fish_out.contains("set -gx NSHVM_MULTISHELL_PATH '"));
    assert!(!fish_out.contains("--on-variable PWD"));

    // Fish with --use-on-cd
    let fish_cd = f.run(&["env", "--shell", "fish", "--use-on-cd"], None);
    assert!(fish_cd.status.success());
    let fish_cd_out = text(&fish_cd.stdout);
    assert!(fish_cd_out.contains("--on-variable PWD"));
    assert!(fish_cd_out.contains("test -f .nsh_version"));
    assert!(fish_cd_out.contains("nshvm use --silent-if-unchanged"));

    // PowerShell without --use-on-cd (also verify pwsh alias)
    let ps = f.run(&["env", "--shell", "powershell"], None);
    assert!(ps.status.success());
    let ps_out = text(&ps.stdout);
    assert!(ps_out.contains("$env:PATH = '"));
    assert!(ps_out.contains("[System.IO.Path]::PathSeparator"));
    assert!(ps_out.contains("$env:NSHVM_MULTISHELL_PATH = '"));
    assert!(!ps_out.contains("Set-LocationWithNshvm"));

    let pwsh_cd = f.run(&["env", "--shell", "pwsh", "--use-on-cd"], None);
    assert!(pwsh_cd.status.success());
    let pwsh_cd_out = text(&pwsh_cd.stdout);
    assert!(pwsh_cd_out.contains("function Set-LocationWithNshvm"));
    assert!(pwsh_cd_out.contains("Microsoft.PowerShell.Management\\Set-Location"));
    assert!(pwsh_cd_out.contains("Set-Alias -Name cd -Value Set-LocationWithNshvm"));
    assert!(pwsh_cd_out.contains(".nsh_version"));
    assert!(pwsh_cd_out.contains("nshvm use --silent-if-unchanged"));

    // Auto-detection from SHELL env var and error when undetectable
    let auto_zsh = f
        .cmd(&["env"], None)
        .env("SHELL", "/usr/bin/zsh")
        .output()
        .unwrap();
    assert!(auto_zsh.status.success());
    assert!(text(&auto_zsh.stdout).contains("export NSHVM_MULTISHELL_PATH='"));

    let auto_fish = f
        .cmd(&["env", "--use-on-cd"], None)
        .env("SHELL", "/usr/local/bin/fish")
        .output()
        .unwrap();
    assert!(auto_fish.status.success());
    assert!(text(&auto_fish.stdout).contains("--on-variable PWD"));

    let auto_ps = f
        .cmd(&["env"], None)
        .env("PSModulePath", "/fake/modules")
        .output()
        .unwrap();
    assert!(auto_ps.status.success());
    assert!(text(&auto_ps.stdout).contains("$env:NSHVM_MULTISHELL_PATH"));

    let no_shell = f.run(&["env"], None);
    assert!(!no_shell.status.success());
    assert!(text(&no_shell.stderr).contains("--shell"));
}

#[test]
fn env_creates_multishell_symlink_and_succeeds_without_installed_version() {
    let f = Fixture::new();

    // Works even before any version is installed or configured
    let empty_env = f.run(&["env", "--shell", "bash"], None);
    assert!(empty_env.status.success());

    // After installing and setting default, env links multishell path to installed bin dir
    write_fake_release(&f.releases, "0.9.0", false);
    assert!(f.run(&["install", "0.9.0"], None).status.success());
    assert!(f.run(&["default", "0.9.0"], None).status.success());

    let out = f.run(&["env", "--shell", "bash"], None);
    assert!(out.status.success());
    let stdout = text(&out.stdout);
    let ms_line = stdout
        .lines()
        .find(|l| l.starts_with("export NSHVM_MULTISHELL_PATH='"))
        .unwrap();
    let ms_path = ms_line
        .trim_start_matches("export NSHVM_MULTISHELL_PATH='")
        .trim_end_matches('\'');
    let target = fs::read_link(ms_path).unwrap();
    assert_eq!(target, f.data.join("versions/0.9.0"));
}

#[test]
fn init_setup_idempotency_preserves_user_content_dry_run_and_uninstall() {
    let f = Fixture::new();
    let bashrc = f.home.join(".bashrc");
    let original = "# my custom bashrc\nexport EDITOR=vim\nalias ll='ls -la'\n";
    fs::write(&bashrc, original).unwrap();

    // --dry-run does not modify the file
    let dry = f.run(&["init", "--shell", "bash", "--dry-run"], None);
    assert!(dry.status.success(), "stderr: {}", text(&dry.stderr));
    assert!(text(&dry.stdout).contains("[dry-run]"));
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), original);

    // First init appends managed block while keeping original content intact
    let first = f.run(&["init", "--shell", "bash"], None);
    assert!(first.status.success(), "stderr: {}", text(&first.stderr));
    let after_first = fs::read_to_string(&bashrc).unwrap();
    assert!(after_first.starts_with(original));
    assert_eq!(after_first.matches(BLOCK_START).count(), 1);
    assert_eq!(after_first.matches(BLOCK_END).count(), 1);
    assert!(after_first.contains(r#"eval "$(nshvm env --shell bash)""#));

    // Re-running init (and `setup` alias) is strictly idempotent
    let second = f.run(&["setup", "--shell", "bash"], None);
    assert!(second.status.success());
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), after_first);

    // Enabling --use-on-cd updates the existing block in place without duplicating
    let with_cd = f.run(&["init", "--shell", "bash", "--use-on-cd"], None);
    assert!(with_cd.status.success());
    let after_cd = fs::read_to_string(&bashrc).unwrap();
    assert_eq!(after_cd.matches(BLOCK_START).count(), 1);
    assert_eq!(after_cd.matches(BLOCK_END).count(), 1);
    assert!(after_cd.contains(r#"eval "$(nshvm env --shell bash --use-on-cd)""#));
    assert!(after_cd.contains("export EDITOR=vim"));
    assert!(after_cd.contains("alias ll='ls -la'"));

    // --dry-run --uninstall leaves file intact
    let dry_un = f.run(
        &["init", "--shell", "bash", "--uninstall", "--dry-run"],
        None,
    );
    assert!(dry_un.status.success());
    assert!(text(&dry_un.stdout).contains("[dry-run]"));
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), after_cd);

    // --uninstall removes the block and restores original content
    let un = f.run(&["init", "--shell", "bash", "--uninstall"], None);
    assert!(un.status.success());
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), original);

    // Repeating --uninstall is a safe no-op
    let un2 = f.run(&["init", "--shell", "bash", "--uninstall"], None);
    assert!(un2.status.success());
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), original);
}

#[test]
fn init_targets_all_four_shells_in_isolated_temp_home() {
    let f = Fixture::new();

    // Zsh via auto-detection from SHELL
    let zsh_res = f
        .cmd(&["init", "--use-on-cd"], None)
        .env("SHELL", "/bin/zsh")
        .output()
        .unwrap();
    assert!(
        zsh_res.status.success(),
        "stderr: {}",
        text(&zsh_res.stderr)
    );
    let zshrc = f.home.join(".zshrc");
    let zsh_content = fs::read_to_string(&zshrc).unwrap();
    assert!(zsh_content.contains(BLOCK_START));
    assert!(zsh_content.contains(r#"eval "$(nshvm env --shell zsh --use-on-cd)""#));

    // Fish creates parent directories under isolated temp HOME
    let fish_dry = f.run(&["init", "--shell", "fish", "--dry-run"], None);
    assert!(fish_dry.status.success());
    let fish_rc = f.home.join(".config/fish/config.fish");
    assert!(!fish_rc.exists(), "dry-run must not create rc file");

    let fish_res = f.run(&["init", "--shell", "fish", "--use-on-cd"], None);
    assert!(fish_res.status.success());
    let fish_content = fs::read_to_string(&fish_rc).unwrap();
    assert!(fish_content.contains("nshvm env --shell fish --use-on-cd | source"));
    assert_eq!(fish_content.matches(BLOCK_START).count(), 1);

    // PowerShell profile under isolated temp HOME
    let ps_res = f.run(&["setup", "--shell", "powershell", "--use-on-cd"], None);
    assert!(ps_res.status.success());
    let ps_rc = if cfg!(windows) {
        f.home
            .join("Documents/PowerShell/Microsoft.PowerShell_profile.ps1")
    } else {
        f.home
            .join(".config/powershell/Microsoft.PowerShell_profile.ps1")
    };
    let ps_content = fs::read_to_string(&ps_rc).unwrap();
    assert!(ps_content
        .contains("nshvm env --shell powershell --use-on-cd | Out-String | Invoke-Expression"));
}

#[test]
fn rc_block_preserves_surrounding_lines_and_rejects_malformed_markers() {
    let block = render_rc_block(Shell::Bash, true);
    let existing = format!(
        "# before\nexport A=1\n\n{BLOCK_START}\neval \"$(nshvm env --shell bash)\"\n{BLOCK_END}\n\n# after\nexport B=2\n"
    );
    let updated = upsert_rc_block(&existing, &block).unwrap();
    assert!(updated.contains("# before\nexport A=1\n"));
    assert!(updated.contains("# after\nexport B=2\n"));
    assert!(updated.contains("--use-on-cd"));
    assert_eq!(updated.matches(BLOCK_START).count(), 1);

    let (cleaned, removed) = remove_rc_block(&updated).unwrap();
    assert!(removed);
    assert!(!cleaned.contains(BLOCK_START));
    assert!(!cleaned.contains(BLOCK_END));
    assert!(cleaned.contains("# before\nexport A=1"));
    assert!(cleaned.contains("# after\nexport B=2"));

    let malformed = format!("# broken\n{BLOCK_START}\neval \"$(nshvm env)\"\n");
    assert!(upsert_rc_block(&malformed, &block).is_err());
    assert!(remove_rc_block(&malformed).is_err());
}

#[cfg(unix)]
#[test]
fn real_bash_and_zsh_cd_hooks_switch_nsh_version() {
    let f = Fixture::new();
    write_fake_release(&f.releases, "0.8.0", false);
    write_fake_release(&f.releases, "0.9.0", false);
    assert!(f.run(&["install", "0.8.0"], None).status.success());
    assert!(f.run(&["install", "0.9.0"], None).status.success());
    assert!(f.run(&["default", "0.8.0"], None).status.success());

    let proj_a = f.tmp.path().join("proj_a");
    let proj_b = f.tmp.path().join("proj_b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    fs::write(proj_a.join(".nsh_version"), "0.9.0\n").unwrap();
    fs::write(proj_b.join(".nsh_version"), "0.8.0\n").unwrap();

    let nshvm_dir = Path::new(env!("CARGO_BIN_EXE_nshvm")).parent().unwrap();
    let base_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{base_path}", nshvm_dir.display());

    for (shell_bin, shell_arg, extra_flags) in [
        ("bash", "bash", vec!["-c"]),
        ("zsh", "zsh", vec!["-f", "-c"]),
    ] {
        if Command::new(shell_bin).arg("--version").output().is_err() {
            continue;
        }
        let script = format!(
            r#"set -e
eval "$(nshvm env --shell {shell_arg} --use-on-cd)"
echo "INIT:$(nsh)"
cd '{}'
echo "A:$(nsh)"
OUT_SAME="$(cd .)"
echo "SAME:$OUT_SAME"
cd '{}'
echo "B:$(nsh)"
"#,
            proj_a.display(),
            proj_b.display()
        );

        let mut cmd = Command::new(shell_bin);
        for flag in extra_flags {
            cmd.arg(flag);
        }
        let out = cmd
            .arg(&script)
            .current_dir(&f.work)
            .env("HOME", &f.home)
            .env("PATH", &test_path)
            .env("NSHVM_DATA_DIR", &f.data)
            .env("NSHVM_CONFIG_DIR", &f.config)
            .env_remove("NSH_VERSION")
            .env_remove("NSHVM_MULTISHELL_PATH")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{shell_bin} failed: stdout={} stderr={}",
            text(&out.stdout),
            text(&out.stderr)
        );
        let stdout = text(&out.stdout);
        assert!(
            stdout.contains("INIT:nsh 0.8.0"),
            "{shell_bin} stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("A:nsh 0.9.0"),
            "{shell_bin} stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("SAME:\n") || stdout.ends_with("SAME:"),
            "{shell_bin} stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("B:nsh 0.8.0"),
            "{shell_bin} stdout:\n{stdout}"
        );
    }
}

#[test]
fn version_spec_parsing_and_range_matching() {
    assert_eq!(
        VersionSpec::parse("0.9.0").unwrap(),
        VersionSpec::Exact(Version::parse("0.9.0").unwrap())
    );
    assert_eq!(
        VersionSpec::parse("v0.9.0").unwrap(),
        VersionSpec::Exact(Version::parse("0.9.0").unwrap())
    );
    assert_eq!(VersionSpec::parse("latest").unwrap(), VersionSpec::Latest);
    assert_eq!(VersionSpec::parse("LATEST").unwrap(), VersionSpec::Latest);
    assert_eq!(VersionSpec::parse("lts").unwrap(), VersionSpec::Lts);
    assert_eq!(VersionSpec::parse("LTS").unwrap(), VersionSpec::Lts);
    assert_eq!(
        VersionSpec::parse("prod").unwrap(),
        VersionSpec::Alias("prod".to_string())
    );
    assert_eq!(
        VersionSpec::parse("v-prod").unwrap(),
        VersionSpec::Alias("v-prod".to_string())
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
            panic!("expected range for '{raw}'");
        };
        assert_eq!(
            highest_matching(&versions, &req),
            Some(Version::parse(want).unwrap()),
            "range '{raw}'"
        );
    }

    for bad in [
        "", " ", "0.9.0.1", "^", ">=", "foo/bar", "../etc", "0.8\n0.9",
    ] {
        assert!(
            VersionSpec::parse(bad).is_err(),
            "expected '{bad}' to be rejected"
        );
    }
}

#[test]
fn alias_crud_persistence_and_resolution_across_commands() {
    let f = Fixture::new();
    write_fake_release(&f.releases, "0.8.0", false);
    write_fake_release(&f.releases, "0.9.0", false);
    fs::write(
        f.releases.join("releases.json"),
        r#"[{"tag_name":"v0.9.0"},{"tag_name":"v0.8.0"}]"#,
    )
    .unwrap();

    assert_eq!(text(&f.run(&["alias"], None).stdout), "No aliases set.");

    // Create alias and read it back
    let set_prod = f.run(&["alias", "prod", "v0.8.0"], None);
    assert!(
        set_prod.status.success(),
        "stderr: {}",
        text(&set_prod.stderr)
    );
    assert_eq!(
        text(&f.run(&["alias", "prod"], None).stdout),
        "prod -> 0.8.0"
    );
    assert_eq!(text(&f.run(&["alias"], None).stdout), "prod -> 0.8.0");

    // Install via alias
    let inst = f.run(&["install", "prod"], None);
    assert!(inst.status.success(), "stderr: {}", text(&inst.stderr));
    assert_eq!(text(&f.run(&["list"], None).stdout), "v0.8.0 (prod)");

    // Unify default with alias mechanism
    let set_def = f.run(&["alias", "default", "prod"], None);
    assert!(
        set_def.status.success(),
        "stderr: {}",
        text(&set_def.stderr)
    );
    assert_eq!(
        text(&f.run(&["list"], None).stdout),
        "v0.8.0 (default, prod)"
    );

    // Current shows resolved version and alias
    let cur = f.run(&["current"], None);
    assert!(cur.status.success(), "stderr: {}", text(&cur.stderr));
    let cur_text = text(&cur.stdout);
    assert!(
        cur_text.contains("v0.8.0") && cur_text.contains("alias: prod"),
        "unexpected current output: {cur_text}"
    );

    // Update alias to 0.9.0 -> use auto-installs 0.9.0 and list updates labels
    assert!(f.run(&["alias", "prod", "0.9.0"], None).status.success());
    assert_eq!(
        text(&f.run(&["alias", "prod"], None).stdout),
        "prod -> 0.9.0"
    );
    let use_prod = f.run(&["use", "prod"], None);
    assert!(
        use_prod.status.success(),
        "stderr: {}",
        text(&use_prod.stderr)
    );
    assert!(text(&use_prod.stdout).contains("Using nsh v0.9.0"));
    assert_eq!(
        text(&f.run(&["list"], None).stdout),
        "v0.8.0\nv0.9.0 (default, prod)"
    );

    // .nsh_version with alias name
    fs::write(f.tmp.path().join("work/.nsh_version"), "prod\n").unwrap();
    let cur_file = f.run(&["current"], None);
    assert!(cur_file.status.success());
    let cur_file_text = text(&cur_file.stdout);
    assert!(
        cur_file_text.contains("v0.9.0") && cur_file_text.contains("alias: prod"),
        "unexpected current output: {cur_file_text}"
    );

    // Cycle and invalid alias checks
    assert!(f.run(&["alias", "a", "0.8.0"], None).status.success());
    assert!(f.run(&["alias", "b", "a"], None).status.success());
    let cyc = f.run(&["alias", "a", "b"], None);
    assert!(!cyc.status.success());
    assert!(text(&cyc.stderr).contains("cyclic"));
    assert!(!f.run(&["alias", "latest", "0.8.0"], None).status.success());
    assert!(!f.run(&["alias", "lts", "0.8.0"], None).status.success());
    assert!(!f.run(&["alias", "v0.9", "0.8.0"], None).status.success());
    assert!(!f
        .run(&["alias", "bad", "nonexistent"], None)
        .status
        .success());

    // Delete aliases
    assert!(f.run(&["unalias", "prod"], None).status.success());
    assert!(!f.run(&["alias", "prod"], None).status.success());
    assert!(f.run(&["unalias", "default"], None).status.success());
    assert!(!f.run(&["default"], None).status.success());
}

#[test]
fn lts_latest_and_semver_ranges_in_cli_and_nsh_version() {
    let f = Fixture::new();
    for v in ["0.8.0", "0.8.1", "0.8.2", "0.9.0", "0.9.2"] {
        write_fake_release(&f.releases, v, false);
    }
    fs::write(
        f.releases.join("releases.json"),
        r#"[
            {"tag_name":"v1.0.0-rc.1","prerelease":true},
            {"tag_name":"v0.9.2"},
            {"tag_name":"v0.9.0"},
            {"tag_name":"v0.8.2","lts":true},
            {"tag_name":"v0.8.1"},
            {"tag_name":"v0.8.0"}
        ]"#,
    )
    .unwrap();

    // install lts resolves explicit LTS release (0.8.2)
    let inst_lts = f.run(&["install", "lts"], None);
    assert!(
        inst_lts.status.success(),
        "stderr: {}",
        text(&inst_lts.stderr)
    );
    assert!(text(&inst_lts.stdout).contains("v0.8.2"));

    // install latest resolves highest stable release (0.9.2)
    let inst_latest = f.run(&["install", "latest"], None);
    assert!(
        inst_latest.status.success(),
        "stderr: {}",
        text(&inst_latest.stderr)
    );
    assert!(text(&inst_latest.stdout).contains("v0.9.2"));

    // default accepts semver range and resolves to local highest matching (0.8.2)
    let def = f.run(&["default", "^0.8"], None);
    assert!(def.status.success(), "stderr: {}", text(&def.stderr));
    assert_eq!(text(&f.run(&["default"], None).stdout), "v0.8.2");

    // .nsh_version with ^0.8, ~0.8.0, 0.8, 0.9, lts, latest
    let vf = f.tmp.path().join("work/.nsh_version");
    for (spec, expected) in [
        ("^0.8", "v0.8.2"),
        ("~0.8.0", "v0.8.2"),
        ("0.8", "v0.8.2"),
        ("0.9", "v0.9.2"),
        ("lts", "v0.8.2"),
        ("latest", "v0.9.2"),
    ] {
        fs::write(&vf, format!("{spec}\n")).unwrap();
        let cur = f.run(&["current"], None);
        assert!(
            cur.status.success(),
            "spec={spec}, stderr={}",
            text(&cur.stderr)
        );
        assert!(
            text(&cur.stdout).contains(expected),
            "spec={spec}, got={}",
            text(&cur.stdout)
        );
        let u = f.run(&["use"], None);
        assert!(
            u.status.success(),
            "spec={spec}, stderr={}",
            text(&u.stderr)
        );
        assert!(
            text(&u.stdout).contains(&format!("Using nsh {expected}")),
            "spec={spec}, got={}",
            text(&u.stdout)
        );
    }

    // Space-separated semver range not satisfied locally -> resolves remote 0.8.1 and auto-installs
    fs::write(&vf, ">=0.8.0 <0.8.2\n").unwrap();
    let cur_missing = f.run(&["current"], None);
    assert!(cur_missing.status.success());
    assert!(
        text(&cur_missing.stdout).contains("v0.8.1")
            && text(&cur_missing.stdout).contains("not installed"),
        "got: {}",
        text(&cur_missing.stdout)
    );
    let use_range = f.run(&["use"], None);
    assert!(
        use_range.status.success(),
        "stderr: {}",
        text(&use_range.stderr)
    );
    assert!(text(&use_range.stdout).contains("Installed nsh v0.8.1"));
    assert!(text(&use_range.stdout).contains("Using nsh v0.8.1"));

    // LTS via release name ("(LTS)") and fallback when no LTS marker exists
    let f2 = Fixture::new();
    write_fake_release(&f2.releases, "0.9.0", false);
    write_fake_release(&f2.releases, "0.8.5", false);
    fs::write(
        f2.releases.join("releases.json"),
        r#"[
            {"tag_name":"v0.9.0","name":"v0.9.0"},
            {"tag_name":"v0.8.5","name":"v0.8.5 (LTS)"}
        ]"#,
    )
    .unwrap();
    let inst_named_lts = f2.run(&["install", "lts"], None);
    assert!(inst_named_lts.status.success());
    assert!(text(&inst_named_lts.stdout).contains("v0.8.5"));

    let f3 = Fixture::new();
    write_fake_release(&f3.releases, "0.9.0", false);
    fs::write(
        f3.releases.join("releases.json"),
        r#"[
            {"tag_name":"v1.0.0-beta.1","prerelease":true},
            {"tag_name":"v0.9.0"},
            {"tag_name":"v0.8.0"}
        ]"#,
    )
    .unwrap();
    let inst_fallback_lts = f3.run(&["install", "lts"], None);
    assert!(inst_fallback_lts.status.success());
    assert!(text(&inst_fallback_lts.stdout).contains("v0.9.0"));
}

#[test]
fn use_auto_installs_with_sha256_and_reports_clear_errors() {
    let f = Fixture::new();
    write_fake_release(&f.releases, "0.8.0", false);
    write_fake_release(&f.releases, "0.8.2", false);
    write_fake_release(&f.releases, "0.9.0", false);
    write_fake_release(&f.releases, "0.9.1", true); // bad SHA-256
    fs::write(
        f.releases.join("releases.json"),
        r#"[
            {"tag_name":"v0.9.0"},
            {"tag_name":"v0.8.2"},
            {"tag_name":"v0.8.0"}
        ]"#,
    )
    .unwrap();

    // Exact version not installed locally -> auto-install and switch
    let u_exact = f.run(&["use", "0.9.0"], None);
    assert!(
        u_exact.status.success(),
        "stderr: {}",
        text(&u_exact.stderr)
    );
    let out = text(&u_exact.stdout);
    assert!(out.contains("Installed nsh v0.9.0"));
    assert!(out.contains("Using nsh v0.9.0"));
    assert!(out.contains(&f.data.join("versions/0.9.0").display().to_string()));
    assert!(f.data.join("versions/0.9.0").is_dir());

    // Range not installed locally -> resolves highest remote (0.8.2), auto-installs and switches
    let u_range = f.run(&["use", "^0.8"], None);
    assert!(
        u_range.status.success(),
        "stderr: {}",
        text(&u_range.stderr)
    );
    assert!(text(&u_range.stdout).contains("Installed nsh v0.8.2"));
    assert!(text(&u_range.stdout).contains("Using nsh v0.8.2"));

    // Auto-install enforces SHA-256 verification
    let u_bad_sha = f.run(&["use", "0.9.1"], None);
    assert!(!u_bad_sha.status.success());
    assert!(text(&u_bad_sha.stderr).contains("sha256 mismatch"));
    assert!(!f.data.join("versions/0.9.1").exists());

    // Nonexistent remote exact version -> clear error
    let u_missing = f.run(&["use", "0.7.0"], None);
    assert!(!u_missing.status.success());
    let err_missing = text(&u_missing.stderr);
    assert!(
        err_missing.contains("0.7.0") && err_missing.contains("v0.8.2"),
        "unexpected error: {err_missing}"
    );
    assert!(!f.data.join("versions/0.7.0").exists());

    // Nonexistent remote range -> clear error
    let u_no_match = f.run(&["use", "^2.0"], None);
    assert!(!u_no_match.status.success());
    assert!(text(&u_no_match.stderr).contains("^2.0"));

    // Local-first works completely offline (remove releases.json), while missing range errors clearly
    fs::remove_file(f.releases.join("releases.json")).unwrap();
    let u_offline_ok = f.run(&["use", "^0.8"], None);
    assert!(
        u_offline_ok.status.success(),
        "stderr: {}",
        text(&u_offline_ok.stderr)
    );
    assert!(text(&u_offline_ok.stdout).contains("Using nsh v0.8.2"));

    let u_offline_err = f.run(&["use", "^3.0"], None);
    assert!(!u_offline_err.status.success());
    assert!(text(&u_offline_err.stderr).contains("^3.0"));
}
