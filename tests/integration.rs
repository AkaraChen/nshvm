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
