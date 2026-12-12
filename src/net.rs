use std::env;
use std::fmt;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context};
use reqwest::blocking::{Client, Response};
use reqwest::{NoProxy, Proxy};

use crate::config::Config;
use crate::Result;

const UA: &str = concat!("nshvm/", env!("CARGO_PKG_VERSION"));
const DEFAULT_GH_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Default)]
pub struct NetworkConfig {
    pub token: Option<String>,
    pub proxy: Option<String>,
    pub no_gh_auth: bool,
    pub no_system_proxy: bool,
    pub gh_bin: Option<String>,
    pub gh_timeout: Option<Duration>,
    pub env_http_proxy: Option<String>,
    pub env_https_proxy: Option<String>,
    pub env_all_proxy: Option<String>,
    pub env_no_proxy: Option<String>,
}

impl fmt::Debug for NetworkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetworkConfig")
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("proxy", &self.proxy)
            .field("no_gh_auth", &self.no_gh_auth)
            .field("no_system_proxy", &self.no_system_proxy)
            .finish_non_exhaustive()
    }
}

impl NetworkConfig {
    pub fn from_env_and_cli(
        cli_token: Option<&str>,
        cli_proxy: Option<&str>,
        cfg: &Config,
    ) -> Self {
        Self {
            token: non_empty(cli_token)
                .or_else(|| env_non_empty("GITHUB_TOKEN"))
                .or_else(|| env_non_empty("GH_TOKEN"))
                .or_else(|| non_empty(cfg.token.as_deref())),
            proxy: non_empty(cli_proxy).or_else(|| non_empty(cfg.proxy.as_deref())),
            no_gh_auth: env_flag("NSHVM_NO_GH_AUTH"),
            no_system_proxy: env_flag("NSHVM_NO_SYSTEM_PROXY"),
            gh_bin: env_non_empty("NSHVM_GH_BIN"),
            gh_timeout: env_non_empty("NSHVM_GH_TIMEOUT_MS")
                .and_then(|v| v.parse().ok())
                .map(Duration::from_millis),
            env_http_proxy: env_non_empty("HTTP_PROXY").or_else(|| env_non_empty("http_proxy")),
            env_https_proxy: env_non_empty("HTTPS_PROXY").or_else(|| env_non_empty("https_proxy")),
            env_all_proxy: env_non_empty("ALL_PROXY").or_else(|| env_non_empty("all_proxy")),
            env_no_proxy: env_non_empty("NO_PROXY").or_else(|| env_non_empty("no_proxy")),
        }
    }
}

pub struct HttpBody {
    pub reader: Box<dyn Read + Send>,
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
            .text()
            .with_context(|| url.to_string())
    }

    pub fn get_reader(&self, url: &str) -> Result<HttpBody> {
        let resp = self.send(url, None)?;
        let content_length = resp.content_length();
        Ok(HttpBody {
            reader: Box::new(resp),
            content_length,
        })
    }

    /// Build a `reqwest::blocking::Client` respecting the 4-tier proxy precedence:
    /// `--proxy` > `config.toml` (`proxy`) > env (`HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY` + `NO_PROXY`)
    /// > OS System Proxy (via `reqwest`'s `system-proxy` / `hyper-util` `client-proxy-system`).
    fn build_client(&self) -> Result<Client> {
        let mut builder = Client::builder().user_agent(UA);

        if let Some(ref explicit) = self.config.proxy {
            let proxy =
                Proxy::all(explicit).with_context(|| format!("invalid proxy URL '{explicit}'"))?;
            builder = builder.no_proxy().proxy(proxy);
        } else if self.config.no_system_proxy {
            builder = builder.no_proxy();
            let no_proxy = self
                .config
                .env_no_proxy
                .as_deref()
                .and_then(NoProxy::from_string);
            if let Some(ref p) = self.config.env_https_proxy {
                let proxy = Proxy::https(p)
                    .with_context(|| format!("invalid proxy URL '{p}'"))?
                    .no_proxy(no_proxy.clone());
                builder = builder.proxy(proxy);
            }
            if let Some(ref p) = self.config.env_http_proxy {
                let proxy = Proxy::http(p)
                    .with_context(|| format!("invalid proxy URL '{p}'"))?
                    .no_proxy(no_proxy.clone());
                builder = builder.proxy(proxy);
            }
            if let Some(ref p) = self.config.env_all_proxy {
                let proxy = Proxy::all(p)
                    .with_context(|| format!("invalid proxy URL '{p}'"))?
                    .no_proxy(no_proxy);
                builder = builder.proxy(proxy);
            }
        }
        // Otherwise reqwest's default `system-proxy` feature automatically checks
        // HTTP_PROXY/HTTPS_PROXY/ALL_PROXY/NO_PROXY first, then falls back to OS System Proxy
        // (macOS SystemConfiguration, Windows Internet Settings registry, Linux env).

        builder.build().context("failed to build HTTP client")
    }

    fn send(&self, url: &str, accept: Option<&str>) -> Result<Response> {
        let client = self.build_client()?;

        let cached_gh = self.gh_token.lock().ok().and_then(|g| g.clone().flatten());
        let initial_token = self.config.token.clone().or(cached_gh);
        let is_anon = initial_token.is_none();

        let (is_rl, primary_err) = match send_once(&client, url, accept, initial_token.as_deref()) {
            Ok(resp) => return Ok(resp),
            Err(err) => err,
        };
        if is_rl && is_anon && !self.config.no_gh_auth {
            if let Some(gh_tok) = self.discover_gh_token() {
                eprintln!(
                    "note: GitHub API rate limit reached; retrying with token from `gh auth token`"
                );
                return send_once(&client, url, accept, Some(&gh_tok)).map_err(|(_, err)| err);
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
    client: &Client,
    url: &str,
    accept: Option<&str>,
    token: Option<&str>,
) -> std::result::Result<Response, (bool, anyhow::Error)> {
    let mut req = client.get(url);
    if let Some(a) = accept {
        req = req.header("Accept", a);
    }
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req.send().map_err(|e| (false, anyhow!("{url}: {e}")))?;
    if resp.status().is_success() {
        return Ok(resp);
    }
    Err(classify_status(url, resp))
}

fn classify_status(url: &str, resp: Response) -> (bool, anyhow::Error) {
    let status = resp.status().as_u16();
    let remaining = resp
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .map(str::to_string);
    let reset = resp
        .headers()
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .map(str::to_string);
    let body = resp.text().unwrap_or_default();
    if matches!(status, 403 | 429)
        && (remaining.as_deref() == Some("0")
            || body.to_ascii_lowercase().contains("rate limit exceeded"))
    {
        (true, format_rate_limit_error(url, status, reset.as_deref()))
    } else {
        (false, anyhow!("{url}: status code {status}"))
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
