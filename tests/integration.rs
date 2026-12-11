use std::env::consts::{ARCH, OS};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;

use flate2::{write::GzEncoder, Compression};
use nshvm::paths::Paths;
use nshvm::release::{asset_name_for, download_and_install, sha256_file, ReleaseSource};
use nshvm::self_update;
use nshvm::version::{find_version_file, resolve_version, Version, VersionSource};
use tempfile::TempDir;

struct Fixture {
    tmp: TempDir,
    data: PathBuf,
    config: PathBuf,
    releases: PathBuf,
    work: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path();
        let work = p.join("work/sub");
        fs::create_dir_all(&work).unwrap();
        Self {
            data: p.join("data"),
            config: p.join("config"),
            releases: p.join("releases"),
            work,
            tmp,
        }
    }

    fn run(&self, args: &[&str], env_ver: Option<&str>) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nshvm"));
        cmd.args(args)
            .current_dir(&self.work)
            .env("NSHVM_DATA_DIR", &self.data)
            .env("NSHVM_CONFIG_DIR", &self.config)
            .env("NSHVM_RELEASES_BASE", &self.releases)
            .env_remove("NSH_VERSION");
        if let Some(v) = env_ver {
            cmd.env("NSH_VERSION", v);
        }
        cmd.output().unwrap()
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
    let src = ReleaseSource::Http {
        api: format!("http://{addr}"),
        dl: format!("http://{addr}/download"),
        github: true,
    };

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
    let src2 = ReleaseSource::Http {
        api: format!("http://{addr2}"),
        dl: format!("http://{addr2}/download"),
        github: true,
    };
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
