use std::net::IpAddr;

/// System-level proxy settings read from the operating system.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemProxyConfig {
    /// Proxy URL for HTTP requests (e.g. `http://127.0.0.1:7890`).
    pub http_proxy: Option<String>,
    /// Proxy URL for HTTPS requests (e.g. `http://127.0.0.1:7890`).
    pub https_proxy: Option<String>,
    /// Fallback SOCKS proxy URL (e.g. `socks5://127.0.0.1:7891`).
    pub socks_proxy: Option<String>,
    /// Bypass entries from the OS (macOS `ExceptionsList`, Windows `ProxyOverride`, Linux `ignore-hosts`).
    pub bypass: Vec<String>,
    /// Whether simple (dotless) hostnames bypass the proxy (macOS `ExcludeSimpleHostnames`, Windows `<local>`).
    pub exclude_simple: bool,
}

impl SystemProxyConfig {
    pub fn is_empty(&self) -> bool {
        self.http_proxy.is_none() && self.https_proxy.is_none() && self.socks_proxy.is_none()
    }

    pub fn should_bypass(&self, host: &str, port: u16) -> bool {
        if self.exclude_simple && !host.is_empty() && !host.contains('.') && !host.contains(':') {
            return true;
        }
        self.bypass
            .iter()
            .any(|entry| matches_bypass_entry(entry, host, port))
    }

    pub fn proxy_for(&self, scheme: &str, host: &str, port: u16) -> Option<&str> {
        if self.should_bypass(host, port) {
            return None;
        }
        match scheme {
            "https" => self.https_proxy.as_deref(),
            "http" => self.http_proxy.as_deref(),
            _ => None,
        }
        .or(self.socks_proxy.as_deref())
    }
}

/// Detect the current operating system's proxy configuration.
///
/// Failures (missing desktop daemon, inaccessible registry/dynamic store, etc.)
/// silently degrade to `None` so callers fall back to direct connections.
pub fn detect_system_proxy() -> Option<SystemProxyConfig> {
    let cfg = detect_platform_system_proxy()?;
    (!cfg.is_empty()).then_some(cfg)
}

/// Normalize a proxy URL for `ureq::Proxy::new`:
/// - Trims surrounding whitespace
/// - Lowercases the scheme prefix
/// - Maps `socks5h://` to `socks5://` (`ureq` 2.x uses `socks::Socks5Stream`,
///   which already performs remote DNS resolution, and rejects the `socks5h` scheme literal)
pub fn normalize_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let lower = scheme.to_ascii_lowercase();
        let mapped = if lower == "socks5h" {
            "socks5"
        } else {
            lower.as_str()
        };
        format!("{mapped}://{rest}")
    } else {
        trimmed.to_string()
    }
}

/// Format an OS-supplied proxy host and optional port into a normalized proxy URL.
pub fn format_proxy_url(default_scheme: &str, raw_host: &str, port: Option<u16>) -> Option<String> {
    let host = raw_host.trim();
    if host.is_empty() {
        return None;
    }
    if host.contains("://") {
        let normalized = normalize_proxy_url(host);
        if let Some(p) = port.filter(|&p| p > 0) {
            // Only append port if the URL does not already specify one.
            let after_scheme = normalized.split_once("://").map_or("", |(_, r)| r);
            let authority = after_scheme.split('/').next().unwrap_or("");
            let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
            let has_port = if let Some(tail) = host_port.strip_prefix('[') {
                tail.contains("]:")
            } else {
                host_port.contains(':')
            };
            if !has_port {
                return Some(format!("{normalized}:{p}"));
            }
        }
        return Some(normalized);
    }

    let port = port.filter(|&p| p > 0);
    // Check if host already includes a port (e.g. `127.0.0.1:7890` or `[::1]:7890`).
    let host_already_has_port = if let Some(tail) = host.strip_prefix('[') {
        tail.contains("]:")
    } else {
        host.rsplit_once(':')
            .is_some_and(|(h, p)| !h.contains(':') && p.parse::<u16>().is_ok())
    };

    if host_already_has_port {
        return Some(format!("{default_scheme}://{host}"));
    }

    let formatted_host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };

    match port {
        Some(p) => Some(format!("{default_scheme}://{formatted_host}:{p}")),
        None => Some(format!("{default_scheme}://{formatted_host}")),
    }
}

/// Match a single `NO_PROXY` or OS bypass entry against a normalized (lowercase, unbracketed) host and port.
pub fn matches_bypass_entry(raw_entry: &str, host: &str, port: u16) -> bool {
    let entry = raw_entry.trim().to_ascii_lowercase();
    if entry.is_empty() {
        return false;
    }
    if entry == "*" {
        return true;
    }

    // CIDR match (e.g. `127.0.0.0/8`, `192.168.0.0/16`, `::1/128`, `fe80::/10`).
    if let Some((net_str, prefix_str)) = entry.split_once('/') {
        if let (Ok(net_ip), Ok(prefix_len), Ok(host_ip)) = (
            net_str.trim_matches(['[', ']']).parse::<IpAddr>(),
            prefix_str.parse::<u8>(),
            host.parse::<IpAddr>(),
        ) {
            return ip_in_cidr(host_ip, net_ip, prefix_len);
        }
    }

    let (pat_host, pat_port) =
        if let Some((h, tail)) = entry.strip_prefix('[').and_then(|s| s.split_once(']')) {
            (
                h,
                tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()),
            )
        } else if let Some((h, p)) = entry
            .rsplit_once(':')
            .filter(|(h, p)| !h.contains(':') && p.parse::<u16>().is_ok())
        {
            (h, p.parse().ok())
        } else {
            (entry.as_str(), None)
        };

    if pat_port.is_some_and(|p| p != port) {
        return false;
    }

    if pat_host.contains('*') {
        return wildcard_match(pat_host, host);
    }

    let pat = pat_host.trim_start_matches('.');
    !pat.is_empty() && (host == pat || host.ends_with(&format!(".{pat}")))
}

fn ip_in_cidr(ip: IpAddr, net: IpAddr, prefix_len: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(ip), IpAddr::V4(net)) => {
            if prefix_len > 32 {
                return false;
            }
            let mask = if prefix_len == 0 {
                0u32
            } else {
                !0u32 << (32 - prefix_len)
            };
            (u32::from(ip) & mask) == (u32::from(net) & mask)
        }
        (IpAddr::V6(ip), IpAddr::V6(net)) => {
            if prefix_len > 128 {
                return false;
            }
            let mask = if prefix_len == 0 {
                0u128
            } else {
                !0u128 << (128 - prefix_len)
            };
            (u128::from(ip) & mask) == (u128::from(net) & mask)
        }
        _ => false,
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }

    let mut rest = text;
    if let Some(first) = parts.first().filter(|s| !s.is_empty()) {
        let Some(after) = rest.strip_prefix(first) else {
            return false;
        };
        rest = after;
    }
    if let Some(last) = parts.last().filter(|s| !s.is_empty()) {
        let Some(before) = rest.strip_suffix(last) else {
            return false;
        };
        rest = before;
    }
    for mid in &parts[1..parts.len() - 1] {
        if mid.is_empty() {
            continue;
        }
        let Some(idx) = rest.find(mid) else {
            return false;
        };
        rest = &rest[idx + mid.len()..];
    }
    true
}

/// Parse Windows `ProxyServer` and optional `ProxyOverride` registry values into `SystemProxyConfig`.
pub fn parse_windows_proxy_settings(
    proxy_server: &str,
    proxy_override: Option<&str>,
) -> Option<SystemProxyConfig> {
    let server = proxy_server.trim();
    if server.is_empty() || server.eq_ignore_ascii_case("direct://") {
        return None;
    }

    let mut cfg = SystemProxyConfig::default();

    for entry in server.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((proto, addr)) = entry.split_once('=') {
            let proto = proto.trim().to_ascii_lowercase();
            let addr = addr.trim();
            match proto.as_str() {
                "http" => cfg.http_proxy = format_proxy_url("http", addr, None),
                "https" => cfg.https_proxy = format_proxy_url("http", addr, None),
                "socks" | "socks5" | "socks4" => {
                    cfg.socks_proxy = format_proxy_url("socks5", addr, None);
                }
                _ => {}
            }
        } else {
            let lower = entry.to_ascii_lowercase();
            if lower.starts_with("socks") {
                cfg.socks_proxy = format_proxy_url("socks5", entry, None);
            } else if let Some(url) = format_proxy_url("http", entry, None) {
                cfg.http_proxy.get_or_insert_with(|| url.clone());
                cfg.https_proxy.get_or_insert(url);
            }
        }
    }

    if cfg.is_empty() {
        return None;
    }

    if let Some(override_str) = proxy_override {
        for raw in override_str.split([';', ',']) {
            let item = raw.trim();
            if item.is_empty() {
                continue;
            }
            if item.eq_ignore_ascii_case("<local>") {
                cfg.exclude_simple = true;
            } else {
                cfg.bypass.push(item.to_string());
            }
        }
    }

    Some(cfg)
}

/// Parse a GVariant string output from `gsettings` (e.g. `'127.0.0.1'`).
pub fn parse_gsettings_string(raw: &str) -> String {
    let s = raw.trim();
    s.strip_prefix('\'')
        .and_then(|v| v.strip_suffix('\''))
        .or_else(|| s.strip_prefix('"').and_then(|v| v.strip_suffix('"')))
        .unwrap_or(s)
        .trim()
        .to_string()
}

/// Parse a GVariant string array output from `gsettings` (e.g. `['localhost', '127.0.0.0/8', '::1']`).
pub fn parse_gsettings_string_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    // Handle `@as []` (empty GVariant typed array)
    let inner = trimmed
        .strip_prefix("@as")
        .map(str::trim)
        .unwrap_or(trimmed);
    let inner = inner
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(inner);
    inner
        .split(',')
        .map(parse_gsettings_string)
        .filter(|s| !s.is_empty())
        .collect()
}

/// Parse KDE Plasma's `kioslaverc` `[Proxy Settings]` section.
pub fn parse_kde_kioslaverc(content: &str) -> Option<SystemProxyConfig> {
    let mut in_section = false;
    let mut proxy_type: Option<&str> = None;
    let mut http_raw: Option<&str> = None;
    let mut https_raw: Option<&str> = None;
    let mut socks_raw: Option<&str> = None;
    let mut no_proxy_raw: Option<&str> = None;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_section = line == "[Proxy Settings]";
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "ProxyType" => proxy_type = Some(v),
            "httpProxy" => http_raw = Some(v),
            "httpsProxy" => https_raw = Some(v),
            "socksProxy" => socks_raw = Some(v),
            "NoProxyFor" => no_proxy_raw = Some(v),
            _ => {}
        }
    }

    // KDE ProxyType=1 means manual proxy configuration.
    if proxy_type != Some("1") {
        return None;
    }

    let parse_kde_addr = |default_scheme: &str, raw: Option<&str>| -> Option<String> {
        let raw = raw?.trim();
        if raw.is_empty() {
            return None;
        }
        // KDE sometimes stores `"http://127.0.0.1 7890"` with space-separated port.
        if let Some((host_part, port_part)) = raw.rsplit_once(' ') {
            if let Ok(port) = port_part.trim().parse::<u16>() {
                return format_proxy_url(default_scheme, host_part, Some(port));
            }
        }
        format_proxy_url(default_scheme, raw, None)
    };

    let mut cfg = SystemProxyConfig {
        http_proxy: parse_kde_addr("http", http_raw),
        https_proxy: parse_kde_addr("http", https_raw),
        socks_proxy: parse_kde_addr("socks5", socks_raw),
        bypass: Vec::new(),
        exclude_simple: false,
    };

    if cfg.is_empty() {
        return None;
    }

    if let Some(np) = no_proxy_raw {
        cfg.bypass = np
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
    }

    Some(cfg)
}

#[cfg(target_os = "macos")]
fn detect_platform_system_proxy() -> Option<SystemProxyConfig> {
    use system_configuration::core_foundation::array::CFArray;
    use system_configuration::core_foundation::base::{CFType, TCFType};
    use system_configuration::core_foundation::dictionary::CFDictionary;
    use system_configuration::core_foundation::number::CFNumber;
    use system_configuration::core_foundation::string::CFString;
    use system_configuration::dynamic_store::SCDynamicStoreBuilder;

    let store = SCDynamicStoreBuilder::new("nshvm").build()?;
    let dict: CFDictionary<CFString, CFType> = store.get_proxies()?;

    let get_i32 = |key: &'static str| -> Option<i32> {
        dict.find(CFString::from_static_string(key))
            .and_then(|v| v.downcast::<CFNumber>())
            .and_then(|n| n.to_i32())
    };
    let get_str = |key: &'static str| -> Option<String> {
        dict.find(CFString::from_static_string(key))
            .and_then(|v| v.downcast::<CFString>())
            .map(|s| s.to_string())
    };

    let mut cfg = SystemProxyConfig::default();

    if get_i32("HTTPEnable") == Some(1) {
        if let Some(host) = get_str("HTTPProxy") {
            let port = get_i32("HTTPPort").and_then(|p| u16::try_from(p).ok());
            cfg.http_proxy = format_proxy_url("http", &host, port);
        }
    }

    if get_i32("HTTPSEnable") == Some(1) {
        if let Some(host) = get_str("HTTPSProxy") {
            let port = get_i32("HTTPSPort").and_then(|p| u16::try_from(p).ok());
            cfg.https_proxy = format_proxy_url("http", &host, port);
        }
    }

    if get_i32("SOCKSEnable") == Some(1) {
        if let Some(host) = get_str("SOCKSProxy") {
            let port = get_i32("SOCKSPort").and_then(|p| u16::try_from(p).ok());
            cfg.socks_proxy = format_proxy_url("socks5", &host, port);
        }
    }

    if cfg.is_empty() {
        return None;
    }

    if get_i32("ExcludeSimpleHostnames") == Some(1) {
        cfg.exclude_simple = true;
    }

    if let Some(exceptions) = dict
        .find(CFString::from_static_string("ExceptionsList"))
        .and_then(|v| v.downcast::<CFArray>())
    {
        for ptr in exceptions.iter() {
            // SAFETY: `ptr` is a valid CFTypeRef borrowed from `exceptions`; `wrap_under_get_rule`
            // retains it properly and `downcast::<CFString>` verifies the CoreFoundation type ID.
            let item = unsafe { CFType::wrap_under_get_rule(*ptr) };
            if let Some(s) = item.downcast::<CFString>() {
                let s = s.to_string();
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    cfg.bypass.push(trimmed.to_string());
                }
            }
        }
    }

    Some(cfg)
}

#[cfg(windows)]
fn detect_platform_system_proxy() -> Option<SystemProxyConfig> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    use winreg::RegKey;

    const INTERNET_SETTINGS: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu
        .open_subkey_with_flags(INTERNET_SETTINGS, KEY_READ)
        .ok()?;
    let enable: u32 = key.get_value("ProxyEnable").ok()?;
    if enable != 1 {
        return None;
    }
    let server: String = key.get_value("ProxyServer").ok()?;
    let override_val: Option<String> = key.get_value("ProxyOverride").ok();
    parse_windows_proxy_settings(&server, override_val.as_deref())
}

#[cfg(target_os = "linux")]
fn detect_platform_system_proxy() -> Option<SystemProxyConfig> {
    detect_gnome_proxy().or_else(detect_kde_proxy)
}

#[cfg(target_os = "linux")]
fn detect_gnome_proxy() -> Option<SystemProxyConfig> {
    use std::process::{Command, Stdio};

    let gsettings_get = |schema: &str, key: &str| -> Option<String> {
        let out = Command::new("gsettings")
            .args(["get", schema, key])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };

    let mode = gsettings_get("org.gnome.system.proxy", "mode")?;
    if parse_gsettings_string(&mode) != "manual" {
        return None;
    }

    let read_proto = |sub: &str, default_scheme: &str| -> Option<String> {
        let schema = format!("org.gnome.system.proxy.{sub}");
        let host = parse_gsettings_string(&gsettings_get(&schema, "host")?);
        if host.is_empty() {
            return None;
        }
        let port = gsettings_get(&schema, "port").and_then(|p| p.trim().parse::<u16>().ok());
        format_proxy_url(default_scheme, &host, port)
    };

    let mut cfg = SystemProxyConfig {
        http_proxy: read_proto("http", "http"),
        https_proxy: read_proto("https", "http"),
        socks_proxy: read_proto("socks", "socks5"),
        bypass: Vec::new(),
        exclude_simple: false,
    };

    if cfg.is_empty() {
        return None;
    }

    if let Some(raw_ignore) = gsettings_get("org.gnome.system.proxy", "ignore-hosts") {
        cfg.bypass = parse_gsettings_string_list(&raw_ignore);
    }

    Some(cfg)
}

#[cfg(target_os = "linux")]
fn detect_kde_proxy() -> Option<SystemProxyConfig> {
    let config_dir = dirs::config_dir()?;
    let content = std::fs::read_to_string(config_dir.join("kioslaverc")).ok()?;
    parse_kde_kioslaverc(&content)
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn detect_platform_system_proxy() -> Option<SystemProxyConfig> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_and_normalize_proxy_urls() {
        assert_eq!(
            format_proxy_url("http", "127.0.0.1", Some(7890)).as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            format_proxy_url("socks5", "127.0.0.1", Some(7891)).as_deref(),
            Some("socks5://127.0.0.1:7891")
        );
        assert_eq!(
            format_proxy_url("http", "127.0.0.1:7890", None).as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            format_proxy_url("http", "::1", Some(7890)).as_deref(),
            Some("http://[::1]:7890")
        );
        assert_eq!(
            format_proxy_url("http", "http://127.0.0.1", Some(7890)).as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            format_proxy_url("socks5", "SOCKS5H://127.0.0.1:1080", None).as_deref(),
            Some("socks5://127.0.0.1:1080")
        );
        assert_eq!(format_proxy_url("http", "   ", Some(7890)), None);
        assert_eq!(
            format_proxy_url("http", "proxy.local", Some(0)).as_deref(),
            Some("http://proxy.local")
        );

        assert_eq!(
            normalize_proxy_url("  HTTP://127.0.0.1:7890  "),
            "http://127.0.0.1:7890"
        );
        assert_eq!(
            normalize_proxy_url("socks5h://user:pass@127.0.0.1:1080"),
            "socks5://user:pass@127.0.0.1:1080"
        );
    }

    #[test]
    fn bypass_matching_domains_wildcards_ports_and_cidr() {
        assert!(matches_bypass_entry("localhost", "localhost", 80));
        assert!(matches_bypass_entry("LOCALHOST", "localhost", 443));
        assert!(matches_bypass_entry("127.0.0.1", "127.0.0.1", 8080));
        assert!(matches_bypass_entry("::1", "::1", 8080));
        assert!(matches_bypass_entry(
            ".internal.corp",
            "api.internal.corp",
            443
        ));
        assert!(matches_bypass_entry(".internal.corp", "internal.corp", 443));
        assert!(!matches_bypass_entry(
            ".internal.corp",
            "notinternal.corp",
            443
        ));

        // Wildcard domains & IPs (macOS ExceptionsList / Windows ProxyOverride)
        assert!(matches_bypass_entry("*.local", "myhost.local", 80));
        assert!(!matches_bypass_entry("*.local", "notlocal", 80));
        assert!(matches_bypass_entry("192.168.*", "192.168.1.42", 80));
        assert!(matches_bypass_entry("192.168.*.*", "192.168.1.42", 80));
        assert!(!matches_bypass_entry("192.168.*", "10.0.0.1", 80));

        // CIDR (macOS ExceptionsList / GNOME ignore-hosts / NO_PROXY)
        assert!(matches_bypass_entry("127.0.0.0/8", "127.0.0.1", 80));
        assert!(matches_bypass_entry("127.0.0.0/8", "127.255.0.1", 80));
        assert!(!matches_bypass_entry("127.0.0.0/8", "10.0.0.1", 80));
        assert!(matches_bypass_entry("10.0.0.0/8", "10.20.30.40", 443));
        assert!(matches_bypass_entry("192.168.0.0/16", "192.168.99.1", 443));
        assert!(matches_bypass_entry("::1/128", "::1", 443));
        assert!(matches_bypass_entry("fe80::/10", "fe80::1", 443));
        assert!(!matches_bypass_entry("fe80::/10", "2001:db8::1", 443));

        // Port-scoped entries
        assert!(matches_bypass_entry("bypass.org:9000", "bypass.org", 9000));
        assert!(!matches_bypass_entry("bypass.org:9000", "bypass.org", 8080));
        assert!(matches_bypass_entry("[::1]:9000", "::1", 9000));
        assert!(!matches_bypass_entry("[::1]:9000", "::1", 8080));

        // Catch-all
        assert!(matches_bypass_entry("*", "api.github.com", 443));
    }

    #[test]
    fn parse_windows_registry_formats() {
        let single = parse_windows_proxy_settings(
            "127.0.0.1:7890",
            Some("<local>;localhost;127.0.0.1;*.local;192.168.*"),
        )
        .unwrap();
        assert_eq!(single.http_proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(single.https_proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(single.socks_proxy, None);
        assert!(single.exclude_simple);
        assert_eq!(
            single.bypass,
            vec!["localhost", "127.0.0.1", "*.local", "192.168.*"]
        );

        let multi = parse_windows_proxy_settings(
            "http=127.0.0.1:7890;https=127.0.0.1:7891;socks=127.0.0.1:7892",
            None,
        )
        .unwrap();
        assert_eq!(multi.http_proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(multi.https_proxy.as_deref(), Some("http://127.0.0.1:7891"));
        assert_eq!(
            multi.socks_proxy.as_deref(),
            Some("socks5://127.0.0.1:7892")
        );
        assert!(!multi.exclude_simple);

        let socks_only = parse_windows_proxy_settings("socks5://127.0.0.1:1080", None).unwrap();
        assert_eq!(socks_only.http_proxy, None);
        assert_eq!(socks_only.https_proxy, None);
        assert_eq!(
            socks_only.socks_proxy.as_deref(),
            Some("socks5://127.0.0.1:1080")
        );

        assert_eq!(parse_windows_proxy_settings("direct://", None), None);
        assert_eq!(parse_windows_proxy_settings("   ", None), None);
    }

    #[test]
    fn parse_linux_gnome_and_kde_formats() {
        assert_eq!(parse_gsettings_string("'manual'\n"), "manual");
        assert_eq!(
            parse_gsettings_string_list("['localhost', '127.0.0.0/8', '::1', '*.local']\n"),
            vec!["localhost", "127.0.0.0/8", "::1", "*.local"]
        );
        assert!(parse_gsettings_string_list("@as []\n").is_empty());

        let kde_ini = r#"
[Other Section]
ProxyType=0

[Proxy Settings]
ProxyType=1
httpProxy=http://127.0.0.1 7890
httpsProxy=http://127.0.0.1:7891
socksProxy=socks5://127.0.0.1:7892
NoProxyFor=localhost,127.0.0.1,*.internal.corp
"#;
        let kde = parse_kde_kioslaverc(kde_ini).unwrap();
        assert_eq!(kde.http_proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(kde.https_proxy.as_deref(), Some("http://127.0.0.1:7891"));
        assert_eq!(kde.socks_proxy.as_deref(), Some("socks5://127.0.0.1:7892"));
        assert_eq!(
            kde.bypass,
            vec!["localhost", "127.0.0.1", "*.internal.corp"]
        );

        let kde_disabled = "[Proxy Settings]\nProxyType=0\nhttpProxy=http://127.0.0.1:7890\n";
        assert_eq!(parse_kde_kioslaverc(kde_disabled), None);
    }

    #[test]
    fn system_proxy_selection_and_detect_never_panics() {
        let sys = SystemProxyConfig {
            http_proxy: Some("http://127.0.0.1:7890".into()),
            https_proxy: None,
            socks_proxy: Some("socks5://127.0.0.1:7891".into()),
            bypass: vec!["*.local".into(), "127.0.0.0/8".into()],
            exclude_simple: true,
        };
        assert_eq!(
            sys.proxy_for("http", "example.com", 80),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            sys.proxy_for("https", "api.github.com", 443),
            Some("socks5://127.0.0.1:7891")
        );
        assert_eq!(sys.proxy_for("http", "localhost", 8080), None);
        assert_eq!(sys.proxy_for("http", "intranet", 80), None);
        assert_eq!(sys.proxy_for("http", "127.0.0.1", 8080), None);
        assert_eq!(sys.proxy_for("https", "box.local", 443), None);

        // Smoke test: OS detection must never panic on any platform.
        let _ = detect_system_proxy();
    }
}
