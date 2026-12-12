use std::env;
use std::fmt;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context};
use url::Url;

use crate::config::Config;
use crate::sysproxy::{
    detect_system_proxy, matches_bypass_entry, normalize_proxy_url, SystemProxyConfig,
};
use crate::Result;

const UA: &str = concat!("nshvm/", env!("CARGO_PKG_VERSION"));
const DEFAULT_GH_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Default)]
pub struct NetworkConfig {
    pub token: Option<String>,
    pub proxy: Option<String>,
    pub no_gh_auth: bool,
    pub gh_bin: Option<String>,
    pub gh_timeout: Option<Duration>,
    pub env_http_proxy: Option<String>,
    pub env_https_proxy: Option<String>,
    pub env_all_proxy: Option<String>,
    pub env_no_proxy: Option<String>,
    pub no_system_proxy: bool,
    pub system_proxy: Option<SystemProxyConfig>,
}

impl fmt::Debug for NetworkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetworkConfig")
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("proxy", &self.proxy)
            .field("no_gh_auth", &self.no_gh_auth)
            .field("no_system_proxy", &self.no_system_proxy)
            .field("system_proxy", &self.system_proxy)
            .finish_non_exhaustive()
    }
}

impl NetworkConfig {
    pub fn from_env_and_cli(
        cli_token: Option<&str>,
        cli_proxy: Option<&str>,
        cfg: &Config,
    ) -> Self {
        let proxy = non_empty(cli_proxy).or_else(|| non_empty(cfg.proxy.as_deref()));
        let no_system_proxy = env_flag("NSHVM_NO_SYSTEM_PROXY");
        let system_proxy = if proxy.is_none() && !no_system_proxy {
            detect_system_proxy()
        } else {
            None
        };
        Self {
            token: non_empty(cli_token)
                .or_else(|| env_non_empty("GITHUB_TOKEN"))
                .or_else(|| env_non_empty("GH_TOKEN"))
                .or_else(|| non_empty(cfg.token.as_deref())),
            proxy,
            no_gh_auth: env_flag("NSHVM_NO_GH_AUTH"),
            gh_bin: env_non_empty("NSHVM_GH_BIN"),
            gh_timeout: env_non_empty("NSHVM_GH_TIMEOUT_MS")
                .and_then(|v| v.parse().ok())
                .map(Duration::from_millis),
            env_http_proxy: env_non_empty("HTTP_PROXY").or_else(|| env_non_empty("http_proxy")),
            env_https_proxy: env_non_empty("HTTPS_PROXY").or_else(|| env_non_empty("https_proxy")),
            env_all_proxy: env_non_empty("ALL_PROXY").or_else(|| env_non_empty("all_proxy")),
            env_no_proxy: env_non_empty("NO_PROXY").or_else(|| env_non_empty("no_proxy")),
            no_system_proxy,
            system_proxy,
        }
    }

    pub fn proxy_for_url(&self, raw_url: &str) -> Option<&str> {
        if let Some(ref explicit) = self.proxy {
            return Some(explicit);
        }
        let Ok(parsed) = Url::parse(raw_url) else {
            return self.env_all_proxy.as_deref();
        };
        let host = parsed
            .host_str()
            .unwrap_or("")
            .trim_matches(['[', ']'])
            .to_ascii_lowercase();
        let port = parsed.port_or_known_default().unwrap_or(0);
        if self
            .env_no_proxy
            .as_deref()
            .is_some_and(|np| matches_no_proxy(np, &host, port))
        {
            return None;
        }
        let env_proxy = match parsed.scheme() {
            "https" => self.env_https_proxy.as_deref(),
            "http" => self.env_http_proxy.as_deref(),
            _ => None,
        }
        .or(self.env_all_proxy.as_deref());
        if env_proxy.is_some() {
            return env_proxy;
        }
        if !self.no_system_proxy {
            if let Some(ref sys) = self.system_proxy {
                return sys.proxy_for(parsed.scheme(), &host, port);
            }
        }
        None
    }
}

pub struct HttpBody {
    pub reader: Box<dyn Read + Send + Sync>,
    pub content_length: Option<u64>,
}

#[derive(Default)]
pub struct HttpClient {
    config: NetworkConfig,
    /// `None` = not attempted; `Some(Some(tok))` = cached; `Some(None)` = unavailable.
    gh_token: Mutex<Option<Option<String>>>,
}

impl fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient")
            .field("config", &self.config)
            .field("gh_token", &"[REDACTED]")
            .finish()
    }
}

impl HttpClient {
    pub fn new(config: NetworkConfig) -> Self {
        Self {
            config,
            gh_token: Mutex::new(None),
        }
    }

    pub fn get_text(&self, url: &str, accept: Option<&str>) -> Result<String> {
        self.send(url, accept)?
            .into_string()
            .with_context(|| url.to_string())
    }

    pub fn get_reader(&self, url: &str) -> Result<HttpBody> {
        let resp = self.send(url, None)?;
        let content_length = resp
            .header("Content-Length")
            .and_then(|s| s.trim().parse().ok());
        Ok(HttpBody {
            reader: resp.into_reader(),
            content_length,
        })
    }

    fn send(&self, url: &str, accept: Option<&str>) -> Result<ureq::Response> {
        let mut builder = ureq::AgentBuilder::new();
        if let Some(proxy_url) = self.config.proxy_for_url(url) {
            let normalized = normalize_proxy_url(proxy_url);
            let proxy = ureq::Proxy::new(&normalized)
                .with_context(|| format!("invalid proxy URL '{proxy_url}'"))?;
            builder = builder.proxy(proxy);
        }
        let agent = builder.build();

        let cached_gh = self.gh_token.lock().ok().and_then(|g| g.clone().flatten());
        let initial_token = self.config.token.clone().or(cached_gh);
        let is_anon = initial_token.is_none();

        let err = match send_once(&agent, url, accept, initial_token.as_deref()) {
            Ok(resp) => return Ok(resp),
            Err(e) => *e,
        };
        let (is_rl, primary_err) = classify_error(url, err);
        if is_rl && is_anon && !self.config.no_gh_auth {
            if let Some(gh_tok) = self.discover_gh_token() {
                eprintln!(
                    "note: GitHub API rate limit reached; retrying with token from `gh auth token`"
                );
                return send_once(&agent, url, accept, Some(&gh_tok))
                    .map_err(|e| classify_error(url, *e).1);
            }
        }
        Err(primary_err)
    }

    fn discover_gh_token(&self) -> Option<String> {
        let mut guard = self.gh_token.lock().ok()?;
        if let Some(ref cached) = *guard {
            return cached.clone();
        }
        let bin = self.config.gh_bin.as_deref().unwrap_or("gh");
        let timeout = self.config.gh_timeout.unwrap_or(DEFAULT_GH_TIMEOUT);
        let discovered = run_gh_auth_token(bin, timeout);
        *guard = Some(discovered.clone());
        discovered
    }
}

fn send_once(
    agent: &ureq::Agent,
    url: &str,
    accept: Option<&str>,
    token: Option<&str>,
) -> std::result::Result<ureq::Response, Box<ureq::Error>> {
    let mut req = agent.get(url).set("User-Agent", UA);
    if let Some(a) = accept {
        req = req.set("Accept", a);
    }
    if let Some(t) = token {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    req.call().map_err(Box::new)
}

fn classify_error(url: &str, err: ureq::Error) -> (bool, anyhow::Error) {
    match err {
        ureq::Error::Status(status, resp) => {
            let remaining = resp
                .header("x-ratelimit-remaining")
                .map(str::trim)
                .map(str::to_string);
            let reset = resp
                .header("x-ratelimit-reset")
                .map(str::trim)
                .map(str::to_string);
            let body = resp.into_string().unwrap_or_default();
            if matches!(status, 403 | 429)
                && (remaining.as_deref() == Some("0")
                    || body.to_ascii_lowercase().contains("rate limit exceeded"))
            {
                (true, format_rate_limit_error(url, status, reset.as_deref()))
            } else {
                (false, anyhow!("{url}: status code {status}"))
            }
        }
        ureq::Error::Transport(t) => (false, anyhow!("{url}: {t}")),
    }
}

fn run_gh_auth_token(gh_bin: &str, timeout: Duration) -> Option<String> {
    let mut child = Command::new(gh_bin)
        .args(["auth", "token"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => {
                let mut out = String::new();
                let _ = child.stdout.take()?.read_to_string(&mut out);
                return non_empty(Some(&out));
            }
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn format_rate_limit_error(url: &str, status: u16, reset: Option<&str>) -> anyhow::Error {
    let reset_note = match reset.filter(|s| !s.is_empty()) {
        Some(raw) => match raw.parse::<u64>() {
            Ok(ts) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                if ts > now {
                    format!(
                        "; rate limit resets at Unix timestamp {ts} (in {}s)",
                        ts - now
                    )
                } else {
                    format!("; rate limit reset timestamp: {ts}")
                }
            }
            Err(_) => format!("; rate limit reset: {raw}"),
        },
        None => String::new(),
    };
    anyhow!(
        "{url}: GitHub API rate limit exceeded (HTTP {status}){reset_note}. \
         Configure a token via --token, GITHUB_TOKEN, GH_TOKEN, or config.toml to increase limits."
    )
}

fn non_empty(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key).ok().and_then(|v| non_empty(Some(&v)))
}

fn env_flag(key: &str) -> bool {
    env_non_empty(key)
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn matches_no_proxy(no_proxy: &str, host: &str, port: u16) -> bool {
    no_proxy
        .split(',')
        .any(|raw| matches_bypass_entry(raw, host, port))
}
