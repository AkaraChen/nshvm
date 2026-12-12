use std::env;
use std::fmt;
use std::io::Read;
use std::net::IpAddr;
use std::process::{Command, Stdio};
use std::sync::{Mutex, Once};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context};
use nyquest::blocking::{Request, Response};
use nyquest::client::CustomProxy;
use nyquest::{BlockingClient, ClientBuilder};

use crate::config::Config;
use crate::Result;

const UA: &str = concat!("nshvm/", env!("CARGO_PKG_VERSION"));
const DEFAULT_GH_TIMEOUT: Duration = Duration::from_secs(3);

static BACKEND_INIT: Once = Once::new();

fn ensure_backend_registered() {
    BACKEND_INIT.call_once(|| {
        #[cfg(target_vendor = "apple")]
        nyquest_backend_nsurlsession::register();

        #[cfg(windows)]
        nyquest_backend_winhttp::register();

        #[cfg(not(any(windows, target_vendor = "apple")))]
        nyquest_backend_curl::register();
    });
}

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

#[derive(Debug, PartialEq, Eq)]
enum ResolvedProxy {
    Custom(String),
    None,
    SystemDefault,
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
            reader: Box::new(resp.into_read()),
            content_length,
        })
    }

    /// Resolve proxy configuration for `url` respecting the 4-tier precedence:
    /// `--proxy` > `config.toml` (`proxy`) > env (`HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY` + `NO_PROXY`)
    /// > OS System Proxy (macOS NSURLSession, Windows WinHTTP, Linux libcurl).
    fn resolve_proxy_for_url(&self, url: &str) -> Result<ResolvedProxy> {
        if let Some(ref explicit) = self.config.proxy {
            validate_proxy_url(explicit)?;
            return Ok(ResolvedProxy::Custom(explicit.clone()));
        }

        let is_https = url
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https:"));
        let env_proxy = if is_https {
            self.config
                .env_https_proxy
                .as_deref()
                .or(self.config.env_all_proxy.as_deref())
        } else {
            self.config
                .env_http_proxy
                .as_deref()
                .or(self.config.env_all_proxy.as_deref())
        };

        if let Some(p) = env_proxy {
            if let Some(ref no_proxy) = self.config.env_no_proxy {
                if matches_no_proxy(url, no_proxy) {
                    return Ok(ResolvedProxy::None);
                }
            }
            validate_proxy_url(p)?;
            return Ok(ResolvedProxy::Custom(p.to_string()));
        }

        if self.config.no_system_proxy {
            Ok(ResolvedProxy::None)
        } else {
            Ok(ResolvedProxy::SystemDefault)
        }
    }

    fn build_client(&self, url: &str) -> Result<BlockingClient> {
        ensure_backend_registered();

        let mut builder = ClientBuilder::default()
            .user_agent(UA)
            .no_caching()
            .no_cookies();

        match self.resolve_proxy_for_url(url)? {
            ResolvedProxy::Custom(proxy_url) => {
                // On Windows, `nyquest-backend-winhttp` formats `http=<val>;https=<val>` for
                // `WinHttpOpen`, which expects `host[:port]` without a `http://` scheme prefix,
                // and bypasses loopback (127.0.0.1 / localhost) unless `<-loopback>` is set.
                #[cfg(windows)]
                let custom = {
                    let authority = proxy_url
                        .split_once("://")
                        .map_or(proxy_url.as_str(), |(_, rest)| rest)
                        .split(['/', '?', '#'])
                        .next()
                        .unwrap_or(proxy_url.as_str())
                        .to_string();
                    CustomProxy::http(authority.clone())
                        .with_https(authority)
                        .with_bypass("<-loopback>")
                };
                #[cfg(not(windows))]
                let custom = {
                    let custom = CustomProxy::http(proxy_url.clone()).with_https(proxy_url);
                    // On libcurl, an unset proxy_bypass lets libcurl fall back to the process
                    // NO_PROXY environment variable. We already evaluated NO_PROXY above (and
                    // explicit --proxy / config.toml must override NO_PROXY=*), so clear it.
                    #[cfg(not(target_vendor = "apple"))]
                    let custom = custom.with_bypass("");
                    custom
                };
                builder = builder.custom_proxy(custom);
            }
            ResolvedProxy::None => {
                builder = builder.no_proxy();
            }
            ResolvedProxy::SystemDefault => {}
        }

        builder
            .build_blocking()
            .context("failed to build HTTP client")
    }

    fn send(&self, url: &str, accept: Option<&str>) -> Result<Response> {
        let client = self.build_client(url)?;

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
    client: &BlockingClient,
    url: &str,
    accept: Option<&str>,
    token: Option<&str>,
) -> std::result::Result<Response, (bool, anyhow::Error)> {
    let mut req = Request::get(url.to_string());
    if let Some(a) = accept {
        req = req.with_header("Accept", a.to_string());
    }
    if let Some(t) = token {
        req = req.with_header("Authorization", format!("Bearer {t}"));
    }
    let resp = client
        .request(req)
        .map_err(|e| (false, anyhow!("{url}: {e}")))?;
    if resp.status().is_successful() {
        return Ok(resp);
    }
    Err(classify_status(url, resp))
}

fn classify_status(url: &str, resp: Response) -> (bool, anyhow::Error) {
    let status = resp.status().code();
    let remaining = resp
        .get_header("x-ratelimit-remaining")
        .ok()
        .and_then(|vals| vals.into_iter().next())
        .map(|s| s.trim().to_string());
    let reset = resp
        .get_header("x-ratelimit-reset")
        .ok()
        .and_then(|vals| vals.into_iter().next())
        .map(|s| s.trim().to_string());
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

/// Validate that a proxy URL uses a supported HTTP/HTTPS scheme and has a valid host (and optional port).
pub fn validate_proxy_url(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        anyhow::bail!("invalid proxy URL '{raw}': missing scheme (expected http:// or https://)");
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        anyhow::bail!(
            "invalid proxy URL '{raw}': unsupported scheme '{scheme}' (only http:// and https:// proxies are supported)"
        );
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, hp)| hp)
        .trim();
    if host_port.is_empty() {
        anyhow::bail!("invalid proxy URL '{raw}': missing host");
    }
    let (host, port_opt) = split_host_port(host_port)
        .ok_or_else(|| anyhow!("invalid proxy URL '{raw}': malformed host or port"))?;
    if host.is_empty() {
        anyhow::bail!("invalid proxy URL '{raw}': empty host");
    }
    if let Some(port_str) = port_opt {
        port_str
            .parse::<u16>()
            .with_context(|| format!("invalid proxy URL '{raw}': invalid port '{port_str}'"))?;
    }
    Ok(())
}

fn split_host_port(host_port: &str) -> Option<(&str, Option<&str>)> {
    if let Some(rest) = host_port.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        if after.is_empty() {
            Some((host, None))
        } else {
            let port = after.strip_prefix(':')?;
            Some((host, Some(port)))
        }
    } else if let Some((host, port)) = host_port.rsplit_once(':') {
        if host.contains(':') {
            // Bare IPv6 address without brackets
            Some((host_port, None))
        } else {
            Some((host, Some(port)))
        }
    } else {
        Some((host_port, None))
    }
}

fn extract_url_host_port(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let (host, port_opt) = split_host_port(host_port)?;
    let port = match port_opt {
        Some(p) => p.parse::<u16>().ok()?,
        None => default_port,
    };
    Some((host.to_ascii_lowercase(), port))
}

/// Evaluate whether `target_url` should bypass proxies according to a `NO_PROXY` list.
/// Supports `*`, exact host, domain suffix (`.example.com` or `example.com`), optional `:port`,
/// IPv4/IPv6 addresses, and CIDR ranges (e.g. `127.0.0.0/8`).
pub fn matches_no_proxy(target_url: &str, no_proxy: &str) -> bool {
    let Some((target_host, target_port)) = extract_url_host_port(target_url) else {
        return false;
    };
    let target_ip = target_host.parse::<IpAddr>().ok();

    for raw_rule in no_proxy.split([',', ';']) {
        let rule = raw_rule.trim();
        if rule.is_empty() {
            continue;
        }
        if rule == "*" {
            return true;
        }

        // CIDR rule (e.g. 127.0.0.0/8 or ::1/128)
        if let Some((net_str, prefix_str)) = rule.split_once('/') {
            if let (Some(ip), Ok(net_ip), Ok(prefix)) = (
                target_ip,
                net_str.trim().parse::<IpAddr>(),
                prefix_str.trim().parse::<u8>(),
            ) {
                if ip_in_cidr(ip, net_ip, prefix) {
                    return true;
                }
            }
            continue;
        }

        let Some((rule_host_raw, rule_port_opt)) = split_host_port(rule) else {
            continue;
        };
        if let Some(p_str) = rule_port_opt {
            if p_str.parse::<u16>().ok() != Some(target_port) {
                continue;
            }
        }
        let rule_host = rule_host_raw.to_ascii_lowercase();
        let trimmed_rule = rule_host.trim_start_matches('.');
        if trimmed_rule.is_empty() {
            continue;
        }
        if target_host == trimmed_rule {
            return true;
        }
        // Domain suffix match (only for non-IP hostnames)
        if target_ip.is_none()
            && target_host.len() > trimmed_rule.len()
            && target_host.ends_with(trimmed_rule)
            && target_host.as_bytes()[target_host.len() - trimmed_rule.len() - 1] == b'.'
        {
            return true;
        }
    }

    false
}

fn ip_in_cidr(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) if prefix <= 32 => {
            let mask = if prefix == 0 {
                0u32
            } else {
                !0u32 << (32 - prefix)
            };
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) if prefix <= 128 => {
            let mask = if prefix == 0 {
                0u128
            } else {
                !0u128 << (128 - prefix)
            };
            (u128::from(a) & mask) == (u128::from(b) & mask)
        }
        _ => false,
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
