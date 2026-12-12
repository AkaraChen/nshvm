#![allow(dead_code)]

use std::env;
use std::env::consts::{ARCH, OS};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use flate2::{write::GzEncoder, Compression};
use nshvm::archive::{asset_name_for_prefix, sha256_file};
use tempfile::TempDir;

pub struct Fixture {
    pub tmp: TempDir,
    pub home: PathBuf,
    pub data: PathBuf,
    pub config: PathBuf,
    pub releases: PathBuf,
    pub work: PathBuf,
    pub bin_dir: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path();
        let (home, work, bin_dir) = (p.join("home"), p.join("work/sub"), p.join("bin"));
        for d in [&home, &work, &bin_dir] {
            fs::create_dir_all(d).unwrap();
        }
        Self {
            home,
            data: p.join("data"),
            config: p.join("config"),
            releases: p.join("releases"),
            work,
            bin_dir,
            tmp,
        }
    }

    pub fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nshvm"));
        cmd.env_clear()
            .args(args)
            .current_dir(&self.work)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("NSHVM_DATA_DIR", &self.data)
            .env("NSHVM_CONFIG_DIR", &self.config)
            .env("NSHVM_RELEASES_BASE", &self.releases)
            .env("NSHVM_NO_SYSTEM_PROXY", "1");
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
            if let Some(val) = env::var_os(key) {
                cmd.env(key, val);
            }
        }
        cmd
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    pub fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    pub fn err(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?}: {}", text(&out.stdout));
        text(&out.stderr)
    }

    pub fn run_base(&self, args: &[&str], base: &str) -> Command {
        let mut c = self.cmd(args);
        c.env("NSHVM_RELEASES_BASE", base);
        c
    }

    pub fn add_release(&self, ver: &str, bad_sha: bool, nested: bool) -> (String, String) {
        write_release(&self.releases, "nsh", ver, bad_sha, nested)
    }

    pub fn write_releases_json(&self, json: &str) {
        fs::create_dir_all(&self.releases).unwrap();
        fs::write(self.releases.join("releases.json"), json).unwrap();
    }

    #[cfg(unix)]
    pub fn write_fake_gh(&self, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.bin_dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(windows)]
    pub fn write_fake_gh_cmd(&self, name: &str, body: &str) -> PathBuf {
        let path = self.bin_dir.join(format!("{name}.cmd"));
        fs::write(&path, format!("@echo off\r\n{body}\r\n")).unwrap();
        path
    }
}

pub fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().to_string()
}

pub fn build_archive(prefix: &str, ver: &str, nested: bool) -> (String, Vec<u8>, String) {
    let tmp = TempDir::new().unwrap();
    let asset = asset_name_for_prefix(prefix, OS, ARCH).unwrap();
    let archive = tmp.path().join(&asset);
    let bin = if OS == "windows" {
        format!("{prefix}.exe")
    } else {
        prefix.into()
    };
    let entry = if nested {
        format!("{prefix}/bin/{bin}")
    } else {
        bin
    };

    if asset.ends_with(".tar.gz") {
        let gz = GzEncoder::new(File::create(&archive).unwrap(), Compression::default());
        let mut tar = tar::Builder::new(gz);
        let add = |tar: &mut tar::Builder<_>, path: &str, data: &[u8], mode: u32| {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(mode);
            h.set_cksum();
            tar.append_data(&mut h, path, data).unwrap();
        };
        if nested {
            add(&mut tar, &format!("{prefix}/README.md"), b"readme\n", 0o644);
        }
        let body = format!("#!/bin/sh\necho {prefix} {ver}\n");
        let mode = if nested { 0o644 } else { 0o755 };
        add(&mut tar, &entry, body.as_bytes(), mode);
        tar.into_inner().unwrap().finish().unwrap();
    } else {
        let mut z = zip::ZipWriter::new(File::create(&archive).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        if nested {
            z.start_file(format!("{prefix}/README.md"), opts).unwrap();
            z.write_all(b"readme\n").unwrap();
        }
        z.start_file(&entry, opts).unwrap();
        z.write_all(format!("fake {prefix} {ver}").as_bytes())
            .unwrap();
        z.finish().unwrap();
    }
    let sha = sha256_file(&archive).unwrap();
    (asset, fs::read(&archive).unwrap(), sha)
}

pub fn write_release(
    base: &Path,
    prefix: &str,
    ver: &str,
    bad_sha: bool,
    nested: bool,
) -> (String, String) {
    let dl = base.join("download").join(format!("v{ver}"));
    fs::create_dir_all(&dl).unwrap();
    let (asset, bytes, actual) = build_archive(prefix, ver, nested);
    fs::write(dl.join(&asset), bytes).unwrap();
    let expected = if bad_sha {
        "0".repeat(64)
    } else {
        actual.clone()
    };
    let sha_line = format!("{expected}  {asset}\n");
    fs::write(dl.join(format!("{asset}.sha256")), sha_line).unwrap();
    (expected, actual)
}

#[derive(Debug, Clone)]
pub struct RecordedReq {
    pub path: String,
    pub auth: Option<String>,
}

pub struct MockServer {
    pub addr: String,
    pub recorded: Arc<Mutex<Vec<RecordedReq>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    pub fn spawn<F>(handler: F) -> Self
    where
        F: Fn(&RecordedReq) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let (rec, handler) = (Arc::clone(&recorded), Arc::new(handler));
        let handle = thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let req = read_req(&s);
                if req.path == "/__shutdown" {
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                    break;
                }
                rec.lock().unwrap().push(req.clone());
                let h = Arc::clone(&handler);
                thread::spawn(move || {
                    let (st, hdrs, body) = h(&req);
                    let mut resp = format!(
                        "HTTP/1.1 {st} OK\r\nContent-Length: {}\r\nConnection: close\r\n",
                        body.len()
                    );
                    for (k, v) in hdrs {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str("\r\n");
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.write_all(&body);
                });
            }
        });
        Self {
            addr,
            recorded,
            handle: Some(handle),
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn requests(&self) -> Vec<RecordedReq> {
        self.recorded.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        shutdown_addr(&self.addr, self.handle.take());
    }
}

fn shutdown_addr(addr: &str, handle: Option<thread::JoinHandle<()>>) {
    if let Ok(mut s) = TcpStream::connect(addr) {
        let _ = s.write_all(b"GET /__shutdown HTTP/1.1\r\nHost: localhost\r\n\r\n");
    }
    if let Some(h) = handle {
        let _ = h.join();
    }
}

fn read_req(stream: &TcpStream) -> RecordedReq {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    let _ = reader.read_line(&mut first);
    let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
    let auth = reader
        .lines()
        .map_while(Result::ok)
        .take_while(|l| !l.is_empty())
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("authorization")
                .then(|| v.trim().to_string())
        });
    RecordedReq { path, auth }
}

pub fn spawn_release_server(prefix: &str, versions: &[(&str, bool)]) -> MockServer {
    let (mut files, mut entries) = (Vec::new(), Vec::new());
    for &(ver, bad_sha) in versions {
        let (asset, bytes, actual) = build_archive(prefix, ver, false);
        let sha = if bad_sha { "0".repeat(64) } else { actual };
        files.push((format!("/download/v{ver}/{asset}"), bytes));
        files.push((
            format!("/download/v{ver}/{asset}.sha256"),
            format!("{sha}  {asset}\n").into_bytes(),
        ));
        entries.push(format!(r#"{{"tag_name":"v{ver}"}}"#));
    }
    let json = format!("[{}]", entries.join(",")).into_bytes();
    files.push(("/releases.json".into(), json));
    MockServer::spawn(
        move |req| match files.iter().find(|(p, _)| p == &req.path) {
            Some((_, body)) => (200, vec![], body.clone()),
            None => (404, vec![], vec![]),
        },
    )
}

pub struct MockProxy {
    pub addr: String,
    pub count: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockProxy {
    pub fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let count = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&count);
        let handle = thread::spawn(move || {
            for mut client in listener.incoming().flatten() {
                let mut rdr = BufReader::new(client.try_clone().unwrap());
                let mut first = String::new();
                let _ = rdr.read_line(&mut first);
                let mut p = first.split_whitespace();
                let (m, tgt) = (
                    p.next().unwrap_or("").to_string(),
                    p.next().unwrap_or("").to_string(),
                );
                let hdrs: Vec<String> = rdr
                    .lines()
                    .map_while(Result::ok)
                    .take_while(|l| !l.is_empty())
                    .collect();
                if tgt == "/__shutdown" {
                    let _ = client.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                    break;
                }
                c.fetch_add(1, Ordering::SeqCst);
                if m == "CONNECT" {
                    let mut up = TcpStream::connect(&tgt).unwrap();
                    client
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .unwrap();
                    let (mut cr, mut uw) = (client.try_clone().unwrap(), up.try_clone().unwrap());
                    thread::spawn(move || {
                        let _ = io::copy(&mut cr, &mut uw);
                    });
                    thread::spawn(move || {
                        let _ = io::copy(&mut up, &mut client);
                    });
                } else if let Some(rest) = tgt.strip_prefix("http://") {
                    let (hp, path) = rest
                        .find('/')
                        .map_or((rest, "/"), |i| (&rest[..i], &rest[i..]));
                    let mut up = TcpStream::connect(hp).unwrap();
                    let fwd = format!("{m} {path} HTTP/1.1\r\n{}\r\n\r\n", hdrs.join("\r\n"));
                    up.write_all(fwd.as_bytes()).unwrap();
                    let _ = io::copy(&mut up, &mut client);
                }
            }
        });
        Self {
            addr,
            count,
            handle: Some(handle),
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn hits(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }
}

impl Drop for MockProxy {
    fn drop(&mut self) {
        shutdown_addr(&self.addr, self.handle.take());
    }
}

pub struct MockSocks5Proxy {
    pub addr: String,
    pub count: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockSocks5Proxy {
    pub fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let count = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (c, s) = (Arc::clone(&count), Arc::clone(&stop));
        let handle = thread::spawn(move || {
            for client in listener.incoming().flatten() {
                if s.load(Ordering::SeqCst) {
                    break;
                }
                let c = Arc::clone(&c);
                thread::spawn(move || {
                    let _ = handle_socks5_client(client, &c);
                });
            }
        });
        Self {
            addr,
            count,
            stop,
            handle: Some(handle),
        }
    }

    pub fn url(&self) -> String {
        format!("socks5://{}", self.addr)
    }

    pub fn socks5h_url(&self) -> String {
        format!("socks5h://{}", self.addr)
    }

    pub fn hits(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }
}

impl Drop for MockSocks5Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(&self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_socks5_client(mut client: TcpStream, count: &AtomicUsize) -> io::Result<()> {
    // 1. Greeting: [VER=5, NMETHODS, METHODS...]
    let mut hdr = [0u8; 2];
    client.read_exact(&mut hdr)?;
    if hdr[0] != 5 {
        return Ok(());
    }
    let mut methods = vec![0u8; hdr[1] as usize];
    client.read_exact(&mut methods)?;
    // Reply: no authentication required (0x00)
    client.write_all(&[5, 0])?;

    // 2. Request: [VER=5, CMD=1(CONNECT), RSV=0, ATYP, DST.ADDR, DST.PORT]
    let mut req = [0u8; 4];
    client.read_exact(&mut req)?;
    if req[0] != 5 || req[1] != 1 {
        return Ok(());
    }
    let target = match req[3] {
        1 => {
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip)?;
            let mut port = [0u8; 2];
            client.read_exact(&mut port)?;
            SocketAddr::from((Ipv4Addr::from(ip), u16::from_be_bytes(port))).to_string()
        }
        3 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len)?;
            let mut host = vec![0u8; len[0] as usize];
            client.read_exact(&mut host)?;
            let mut port = [0u8; 2];
            client.read_exact(&mut port)?;
            format!(
                "{}:{}",
                String::from_utf8_lossy(&host),
                u16::from_be_bytes(port)
            )
        }
        4 => {
            let mut ip = [0u8; 16];
            client.read_exact(&mut ip)?;
            let mut port = [0u8; 2];
            client.read_exact(&mut port)?;
            SocketAddr::from((Ipv6Addr::from(ip), u16::from_be_bytes(port))).to_string()
        }
        _ => return Ok(()),
    };

    let mut upstream = TcpStream::connect(&target)?;
    count.fetch_add(1, Ordering::SeqCst);
    // Reply: succeeded, BND.ADDR = 0.0.0.0:0
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])?;

    let (mut cr, mut uw) = (client.try_clone()?, upstream.try_clone()?);
    let t1 = thread::spawn(move || {
        let _ = io::copy(&mut cr, &mut uw);
        let _ = uw.shutdown(std::net::Shutdown::Write);
    });
    let _ = io::copy(&mut upstream, &mut client);
    let _ = client.shutdown(std::net::Shutdown::Write);
    let _ = t1.join();
    Ok(())
}
