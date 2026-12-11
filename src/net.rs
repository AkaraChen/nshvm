use std::env;
use std::fmt;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::Config;
use crate::Result;

const UA: &str = concat!("nshvm/", env!("CARGO_PKG_VERSION"));
const DEFAULT_GH_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct NetworkConfig {
    pub token: Option<String>,
    pub proxy: Option<String>,
    pub no_gh_auth: bool,
    pub gh_bin: String,
    pub gh_timeout: Duration,
    pub env_http_proxy: Option<String>,
    pub env_https_proxy: Option<String>,
    pub env_all_proxy: Option<String>,
    pub env_no_proxy: Option<String>,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            token: None,
            proxy: None,
            no_gh_auth: false,
            gh_bin: "gh".to_string(),
            gh_timeout: DEFAULT_GH_TIMEOUT,
            env_http_proxy: None,
            env_https_proxy: None,
            env_all_proxy: None,
            env_no_proxy: None,
        }
    }
}

impl fmt::Debug for NetworkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetworkConfig")
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("proxy", &self.proxy)
            .field("no_gh_auth", &self.no_gh_auth)
            .field("gh_bin", &self.gh_bin)
            .field("gh_timeout", &self.gh_timeout)
            .field("env_http_proxy", &self.env_http_proxy)
            .field("env_https_proxy", &self.env_https_proxy)
            .field("env_all_proxy", &self.env_all_proxy)
            .field("env_no_proxy", &self.env_no_proxy)
            .finish()
    }
}

impl NetworkConfig {
    pub fn from_env_and_cli(
        cli_token: Option<&str>,
        cli_proxy: Option<&str>,
        file_config: &Config,
    ) -> Self {
        let token = non_empty(cli_token)
            .or_else(|| env_non_empty("GITHUB_TOKEN"))
            .or_else(|| env_non_empty("GH_TOKEN"))
            .or_else(|| non_empty(file_config.token.as_deref()));

        let proxy = non_empty(cli_proxy).or_else(|| non_empty(file_config.proxy.as_deref()));

        let no_gh_auth = env_non_empty("NSHVM_NO_GH_AUTH").is_some_and(|v| {
            matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
        });

        let gh_bin = env_non_empty("NSHVM_GH_BIN").unwrap_or_else(|| "gh".to_string());

        let gh_timeout = env_non_empty("NSHVM_GH_TIMEOUT_MS")
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_GH_TIMEOUT);

        Self {
            token,
            proxy,
            no_gh_auth,
            gh_bin,
            gh_timeout,
            env_http_proxy: env_non_empty("HTTP_PROXY").or_else(|| env_non_empty("http_proxy")),
            env_https_proxy: env_non_empty("HTTPS_PROXY").or_else(|| env_non_empty("https_proxy")),
            env_all_proxy: env_non_empty("ALL_PROXY").or_else(|| env_non_empty("all_proxy")),
            env_no_proxy: env_non_empty("NO_PROXY").or_else(|| env_non_empty("no_proxy")),
        }
    }

    pub fn proxy_for_url(&self, url: &str) -> Option<&str> {
        if let Some(ref explicit) = self.proxy {
            return Some(explicit.as_str());
        }
        let Some((scheme, host, port)) = parse_url_scheme_host_port(url) else {
            return self.env_all_proxy.as_deref();
        };
        if let Some(ref no_proxy) = self.env_no_proxy {
            if matches_no_proxy(no_proxy, &host, port) {
                return None;
            }
        }
        match scheme.as_str() {
            "https" => self
                .env_https_proxy
                .as_deref()
                .or(self.env_all_proxy.as_deref()),
            "http" => self
                .env_http_proxy
                .as_deref()
                .or(self.env_all_proxy.as_deref()),
            _ => self.env_all_proxy.as_deref(),
        }
    }
}

pub struct HttpBody {
    pub reader: Box<dyn Read + Send + Sync>,
    pub content_length: Option<u64>,
}

pub struct HttpClient {
    config: NetworkConfig,
    /// `None` = not attempted yet; `Some(Some(tok))` = token found; `Some(None)` = unavailable.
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

impl Default for HttpClient {
    fn default() -> Self {
        Self::new(NetworkConfig::default())
    }
}

impl HttpClient {
    pub fn new(config: NetworkConfig) -> Self {
        Self {
            config,
            gh_token: Mutex::new(None),
        }
    }

    pub fn config(&self) -> &NetworkConfig {
        &self.config
    }

    pub fn get_text(&self, url: &str, accept: Option<&str>) -> Result<String> {
        let resp = self.send_with_rate_limit_fallback(url, accept)?;
        resp.into_string().map_err(|e| format!("{url}: {e}"))
    }

    pub fn get_reader(&self, url: &str) -> Result<HttpBody> {
        let resp = self.send_with_rate_limit_fallback(url, None)?;
        let content_length = resp
            .header("Content-Length")
            .and_then(|s| s.trim().parse::<u64>().ok());
        Ok(HttpBody {
            reader: resp.into_reader(),
            content_length,
        })
    }

    fn build_agent(&self, url: &str) -> Result<ureq::Agent> {
        let mut builder = ureq::AgentBuilder::new();
        if let Some(proxy_url) = self.config.proxy_for_url(url) {
            let proxy = ureq::Proxy::new(proxy_url)
                .map_err(|e| format!("invalid proxy URL '{proxy_url}': {e}"))?;
            builder = builder.proxy(proxy);
        }
        Ok(builder.build())
    }

    fn current_token(&self) -> (Option<String>, bool) {
        if let Some(ref t) = self.config.token {
            return (Some(t.clone()), false);
        }
        if let Ok(guard) = self.gh_token.lock() {
            if let Some(Some(ref t)) = *guard {
                return (Some(t.clone()), false);
            }
        }
        (None, true)
    }

    fn send_once(
        &self,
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

    fn send_with_rate_limit_fallback(
        &self,
        url: &str,
        accept: Option<&str>,
    ) -> Result<ureq::Response> {
        let agent = self.build_agent(url)?;
        let (initial_token, is_anonymous) = self.current_token();

        match self.send_once(&agent, url, accept, initial_token.as_deref()) {
            Ok(resp) => Ok(resp),
            Err(err) => match *err {
                ureq::Error::Status(status, resp) => {
                    let remaining = resp
                        .header("x-ratelimit-remaining")
                        .map(|s| s.trim().to_string());
                    let reset = resp
                        .header("x-ratelimit-reset")
                        .map(|s| s.trim().to_string());
                    let body = resp.into_string().unwrap_or_default();

                    if is_rate_limit(status, remaining.as_deref(), &body) {
                        if is_anonymous && !self.config.no_gh_auth {
                            if let Some(gh_tok) = self.discover_gh_token() {
                                eprintln!(
                                    "note: GitHub API rate limit reached; retrying with token from `gh auth token`"
                                );
                                return match self.send_once(&agent, url, accept, Some(&gh_tok)) {
                                    Ok(retry_resp) => Ok(retry_resp),
                                    Err(retry_err) => match *retry_err {
                                        ureq::Error::Status(st, r) => {
                                            let r_rem = r
                                                .header("x-ratelimit-remaining")
                                                .map(|s| s.trim().to_string());
                                            let r_reset = r
                                                .header("x-ratelimit-reset")
                                                .map(|s| s.trim().to_string());
                                            let r_body = r.into_string().unwrap_or_default();
                                            if is_rate_limit(st, r_rem.as_deref(), &r_body) {
                                                Err(format_rate_limit_error(
                                                    url,
                                                    st,
                                                    r_reset.as_deref(),
                                                ))
                                            } else {
                                                Err(format!("{url}: status code {st}"))
                                            }
                                        }
                                        ureq::Error::Transport(t) => Err(format!("{url}: {t}")),
                                    },
                                };
                            }
                        }
                        return Err(format_rate_limit_error(url, status, reset.as_deref()));
                    }
                    Err(format!("{url}: status code {status}"))
                }
                ureq::Error::Transport(t) => Err(format!("{url}: {t}")),
            },
        }
    }

    fn discover_gh_token(&self) -> Option<String> {
        let mut guard = self.gh_token.lock().ok()?;
        if let Some(ref cached) = *guard {
            return cached.clone();
        }
        let discovered = run_gh_auth_token(&self.config.gh_bin, self.config.gh_timeout);
        *guard = Some(discovered.clone());
        discovered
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
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = stdout.read_to_string(&mut out);
                }
                let tok = out.trim().to_string();
                return (!tok.is_empty()).then_some(tok);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn is_rate_limit(status: u16, remaining: Option<&str>, body: &str) -> bool {
    if status != 403 && status != 429 {
        return false;
    }
    if remaining == Some("0") {
        return true;
    }
    body.to_ascii_lowercase().contains("rate limit exceeded")
}

fn format_rate_limit_error(url: &str, status: u16, reset: Option<&str>) -> String {
    let mut msg = format!("{url}: GitHub API rate limit exceeded (HTTP {status})");
    if let Some(raw_reset) = reset.filter(|s| !s.is_empty()) {
        if let Ok(ts) = raw_reset.parse::<u64>() {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if ts > now {
                msg.push_str(&format!(
                    "; rate limit resets at Unix timestamp {ts} (in {}s)",
                    ts - now
                ));
            } else {
                msg.push_str(&format!("; rate limit reset timestamp: {ts}"));
            }
        } else {
            msg.push_str(&format!("; rate limit reset: {raw_reset}"));
        }
    }
    msg.push_str(
        ". Configure a token via --token, GITHUB_TOKEN, GH_TOKEN, or config.toml to increase limits.",
    );
    msg
}

fn non_empty(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key).ok().and_then(|v| {
        let t = v.trim();
        (!t.is_empty()).then(|| t.to_string())
    })
}

fn parse_url_scheme_host_port(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit('@').next()?;
    let default_port = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => 0,
    };
    if let Some(after_open) = hostport.strip_prefix('[') {
        let (host, tail) = after_open.split_once(']')?;
        let port = tail
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        Some((scheme, host.to_ascii_lowercase(), port))
    } else if let Some((host, port_str)) = hostport.rsplit_once(':') {
        let port = port_str.parse::<u16>().unwrap_or(default_port);
        Some((scheme, host.to_ascii_lowercase(), port))
    } else {
        Some((scheme, hostport.to_ascii_lowercase(), default_port))
    }
}

fn matches_no_proxy(no_proxy: &str, host: &str, port: u16) -> bool {
    let host = host.to_ascii_lowercase();
    for raw in no_proxy.split(',') {
        let entry = raw.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let (pat_host, pat_port) = if let Some(after_open) = entry.strip_prefix('[') {
            if let Some((h, tail)) = after_open.split_once(']') {
                (
                    h,
                    tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()),
                )
            } else {
                (entry.as_str(), None)
            }
        } else if let Some((h, p)) = entry.rsplit_once(':') {
            if let Ok(parsed) = p.parse::<u16>() {
                (h, Some(parsed))
            } else {
                (entry.as_str(), None)
            }
        } else {
            (entry.as_str(), None)
        };

        if let Some(pp) = pat_port {
            if pp != port {
                continue;
            }
        }

        let pat = pat_host.trim_start_matches('.');
        if pat.is_empty() {
            continue;
        }
        if host == pat || host.ends_with(&format!(".{pat}")) {
            return true;
        }
    }
    false
}
