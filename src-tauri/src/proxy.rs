//! Proxy configuration for WebView2 tabs AND backend HTTP clients.
//!
//! WebView2 fixes the proxy at webview *creation* time via Chromium's
//! `--proxy-server` switch, so WebView2 args only affect tabs opened after the
//! config was saved (`create_tab_inner` reads them per tab). Backend HTTP
//! clients (LLM, curl, download, MCP client) read `ProxySettings` per request
//! via `client_for_request` in `net.rs` and the pure `backend_proxy_plan` here.
//!
//! Note: wry always passes `--disable-features=msWebOOUI,msPdfOOUI,
//! msSmartScreenProtection` unless `additional_browser_args` is set, so any
//! args we produce must re-include them (see `DEFAULT_WRY_FEATURES`).

use crate::storage::config::{ProxyMode, ProxySettings};

/// Normalized `(scheme, host, port)` for a manual proxy.
///
/// The host is validated with `url::Host::parse` (rejecting paths, spaces,
/// credentials, ports and command-line flags) so interpolating it into a
/// Chromium switch or a `scheme://host:port` URL can never smuggle extra
/// arguments or authority components.
/// Validate and canonicalize a manual proxy host: reject control characters (CR/LF/NUL/tab)
/// BEFORE trimming, accept bare or bracketed IPv6, and parse domains via url::Host.
fn normalized_manual_host(raw: &str) -> Result<String, String> {
    if raw.chars().any(char::is_control) {
        return Err("manual proxy host contains control characters".into());
    }
    let host = raw.trim();
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return Err("manual proxy host is empty or contains whitespace".into());
    }
    // Bare or bracketed IPv6 literal -> canonical compressed address in [].
    let v6_candidate = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    if let Some(inner) = v6_candidate {
        let addr: std::net::Ipv6Addr = inner
            .parse()
            .map_err(|_| "invalid bracketed IPv6 proxy host".to_string())?;
        return Ok(format!("[{addr}]"));
    }
    if host.starts_with('[') || host.ends_with(']') || host.contains(':') {
        let addr: std::net::Ipv6Addr = host
            .parse()
            .map_err(|_| "manual proxy host must not contain port/colon unless IPv6".to_string())?;
        return Ok(format!("[{addr}]"));
    }
    match url::Host::parse(host).map_err(|e| format!("invalid manual proxy host: {e}"))? {
        url::Host::Ipv4(v4) => Ok(v4.to_string()),
        url::Host::Domain(d) => Ok(d),
        url::Host::Ipv6(v6) => Ok(format!("[{v6}]")),
    }
}

fn normalized_manual_parts(proxy: &ProxySettings) -> Result<(String, String, u16), String> {
    if proxy.port == 0 {
        return Err("manual proxy port is 0".into());
    }
    let host_str = normalized_manual_host(&proxy.host)?;
    let scheme = match proxy.scheme.trim().to_ascii_lowercase().as_str() {
        "" | "http" => "http",
        "https" => "https",
        "socks5" => "socks5",
        other => return Err(format!("unsupported manual proxy scheme {other:?}")),
    };
    Ok((scheme.to_string(), host_str, proxy.port))
}

/// Canonical proxy URL for `Manual` mode (`http://h:p`, `https://h:p`,
/// `socks5://h:p`), or an error explaining why it is unusable. Never panics.
pub(crate) fn manual_proxy_url(proxy: &ProxySettings) -> Result<String, String> {
    let (scheme, host, port) = normalized_manual_parts(proxy)?;
    Ok(format!("{scheme}://{host}:{port}"))
}

/// Normalized proxy fingerprint for `net.rs`'s client cache key: changes to
/// mode/scheme/host/port always produce a different key, so a saved proxy
/// change takes effect on the very next request without restarting.
pub(crate) fn proxy_fingerprint(proxy: &ProxySettings) -> String {
    match proxy.mode {
        ProxyMode::Manual => match normalized_manual_parts(proxy) {
            Ok((scheme, host, port)) => format!("manual|{scheme}|{host}|{port}"),
            Err(_) => format!(
                "manual-invalid|{}|{}|{}",
                proxy.scheme.trim().to_ascii_lowercase(),
                proxy.host.trim().to_ascii_lowercase(),
                proxy.port
            ),
        },
        mode => format!(
            "{mode:?}|{}|{}|{}",
            proxy.scheme.trim().to_ascii_lowercase(),
            proxy.host.trim().to_ascii_lowercase(),
            proxy.port
        ),
    }
}

/// Pure proxy routing decision for backend HTTP clients. `loopback` is the
/// loopback property of the TARGET URL (127.0.0.0/8, ::1, localhost).
///
/// - Loopback targets ALWAYS go direct (`.no_proxy()`) in every mode, so local
///   Ollama / vLLM prompts and `Authorization` headers never reach a proxy.
/// - `Off` maps to `Direct` (`.no_proxy()` also disables reqwest's system/env
///   proxy matcher, honoring "Direct connection, ignores system proxy").
/// - `Manual` maps to `Ok(Manual(url))` for valid config, and `Err` for invalid
///   config (fail-closed: callers must never fall back to direct or system proxy).
/// - `System` maps to `Ok(System)` (reqwest system/env proxy matcher enabled).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum BackendProxyPlan {
    Direct,
    Manual(String),
    System,
}

pub(crate) fn backend_proxy_plan(
    proxy: &ProxySettings,
    is_loopback: bool,
) -> Result<BackendProxyPlan, String> {
    if is_loopback {
        // Loopback bypass is intentional in every mode (local Ollama / vLLM
        // prompts and Authorization headers never leave this machine), so it is
        // not a fallback when the Manual proxy itself is misconfigured.
        return Ok(BackendProxyPlan::Direct);
    }
    match proxy.mode {
        ProxyMode::Off => Ok(BackendProxyPlan::Direct),
        ProxyMode::System => Ok(BackendProxyPlan::System),
        ProxyMode::Manual => manual_proxy_url(proxy).map(BackendProxyPlan::Manual).map_err(|e| {
            format!(
                "manual proxy is invalid ({e}); refusing to fall back to direct/system proxy (fail-closed)"
            )
        }),
    }
}

/// Whether `resolve_to_addrs` DNS pinning constrains the IP a request actually
/// connects to for a **fixed** plan. Only true for [`BackendProxyPlan::Direct`]:
/// under `Manual` (HTTP CONNECT / SOCKS) or an intercepted `System` proxy, the
/// target hostname is handed to the proxy, which resolves it independently.
///
/// `System` is a configured mode, not proof a proxy will be used: when the
/// system/env proxy matcher does not intercept a URL the connection is direct.
/// Per-target callers should use [`resolve_target_proxy`] (and its
/// `client_plan` / `proxy_dns_unpinned`) rather than assuming `System` proxies.
pub(crate) fn proxy_dns_pin_effective(plan: &BackendProxyPlan) -> bool {
    matches!(plan, BackendProxyPlan::Direct)
}

/// System/env proxy rules matching reqwest 0.13 (`hyper-util` `Matcher::from_system`):
/// `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` (uppercase then lowercase), `NO_PROXY`,
/// `REQUEST_METHOD` CGI opt-out, and on Windows `Internet Settings` registry values
/// when no corresponding env value is set. reqwest's matcher does not execute PAC
/// scripts, so neither do we.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SystemProxyMatcher {
    http: Option<String>,
    https: Option<String>,
    all: Option<String>,
    no: Vec<NoProxyEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NoProxyEntry {
    /// `"*"` — hyper-util matches this in its domain list (any domain name).
    All,
    Ip(std::net::IpAddr),
    Cidr {
        addr: std::net::IpAddr,
        prefix: u8,
    },
    Domain(String),
}

impl SystemProxyMatcher {
    /// Pure constructor from raw proxy/no-proxy strings (empty string = unset).
    /// Never touches process env or the OS registry, so tests need no env lock.
    pub(crate) fn from_parts(http: &str, https: &str, all: &str, no: &str, is_cgi: bool) -> Self {
        if is_cgi {
            // hyper-util `Builder::build` disables every proxy in CGI mode.
            return Self::default();
        }
        Self {
            http: parse_proxy_value(http),
            https: parse_proxy_value(https),
            all: parse_proxy_value(all),
            no: parse_no_proxy(no),
        }
    }

    /// Snapshot of current process env + OS system proxy settings. Built fresh
    /// per use so a proxy toggle is reflected without waiting for client cache TTL.
    pub(crate) fn from_system() -> Self {
        let is_cgi = std::env::var_os("REQUEST_METHOD").is_some();
        if is_cgi {
            return Self::default();
        }
        let env_http = first_env(&["HTTP_PROXY", "http_proxy"]);
        let env_https = first_env(&["HTTPS_PROXY", "https_proxy"]);
        let env_all = first_env(&["ALL_PROXY", "all_proxy"]);
        let env_no = first_env(&["NO_PROXY", "no_proxy"]);

        #[cfg(windows)]
        let (os_http, os_https, os_no) = read_windows_proxy();
        #[cfg(not(windows))]
        let (os_http, os_https, os_no): (Option<String>, Option<String>, Option<String>) =
            (None, None, None);

        Self::from_merged_env_and_os(
            env_http.as_deref(),
            env_https.as_deref(),
            env_all.as_deref(),
            env_no.as_deref(),
            os_http.as_deref(),
            os_https.as_deref(),
            os_no.as_deref(),
        )
    }

    /// hyper-util `win::with_system` precedence: OS values fill `http`/`https`
    /// only when the corresponding env string is empty, `ProxyOverride` fills
    /// `no` only when the `NO_PROXY` env string is empty, and `ALL_PROXY` is the
    /// fallback for each scheme inside `from_parts`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_merged_env_and_os(
        env_http: Option<&str>,
        env_https: Option<&str>,
        env_all: Option<&str>,
        env_no: Option<&str>,
        os_http: Option<&str>,
        os_https: Option<&str>,
        os_no: Option<&str>,
    ) -> Self {
        let pick = |env: Option<&str>, os: Option<&str>| -> String {
            match env {
                Some(s) if !s.is_empty() => s.to_string(),
                _ => os.unwrap_or("").to_string(),
            }
        };
        Self::from_parts(
            &pick(env_http, os_http),
            &pick(env_https, os_https),
            env_all.unwrap_or(""),
            &pick(env_no, os_no),
            false,
        )
    }

    /// Whether this matcher routes `url` through a proxy (after `NO_PROXY`).
    pub(crate) fn intercepts(&self, url: &url::Url) -> bool {
        let scheme = url.scheme();
        if scheme != "http" && scheme != "https" {
            return false;
        }
        let Some(raw_host) = url.host_str().filter(|h| !h.is_empty()) else {
            return false;
        };
        let host_for_ip = raw_host.trim_matches(|c| c == '[' || c == ']');
        if let Ok(ip) = host_for_ip.parse::<std::net::IpAddr>() {
            // hyper-util `NoProxy::contains` checks only IP/CIDR rules for literal IPs.
            let bypassed = self.no.iter().any(|entry| match entry {
                NoProxyEntry::Ip(addr) => *addr == ip,
                NoProxyEntry::Cidr { addr, prefix } => ip_in_cidr(ip, *addr, *prefix),
                NoProxyEntry::All | NoProxyEntry::Domain(_) => false,
            });
            if bypassed {
                return false;
            }
        } else {
            let host_lower = raw_host.to_ascii_lowercase();
            let bypassed = self.no.iter().any(|entry| match entry {
                NoProxyEntry::All => true,
                NoProxyEntry::Domain(d) => domain_matches_no_proxy(d, &host_lower),
                NoProxyEntry::Ip(_) | NoProxyEntry::Cidr { .. } => false,
            });
            if bypassed {
                return false;
            }
        }

        let scheme_proxy = if scheme == "http" {
            self.http.is_some()
        } else {
            self.https.is_some()
        };
        scheme_proxy || self.all.is_some()
    }
}

/// Per-target resolution of a configured plan into the client plan to build and
/// whether the proxy resolves the target's domain name itself (unpinned).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedProxyTarget {
    /// Plan to build the HTTP client from. `System` with no matching proxy maps
    /// to `Direct` on non-macOS so the client explicitly uses `.no_proxy()` and
    /// its IP pins are guaranteed to constrain the connection (on macOS, where
    /// SystemConfiguration proxies outside env are not read here, `System` is
    /// kept for the client so OS proxy routing is never silently bypassed).
    pub(crate) client_plan: BackendProxyPlan,
    /// True when a proxy will resolve a domain target hostname independently of
    /// local `resolve_to_addrs` pins. False for `Direct`, for literal IP targets
    /// (no proxy DNS needed), and for `System` URLs no system/env proxy intercepts.
    pub(crate) proxy_dns_unpinned: bool,
}

pub(crate) fn resolve_target_proxy(plan: &BackendProxyPlan, url: &url::Url) -> ResolvedProxyTarget {
    resolve_target_proxy_with(plan, url, &SystemProxyMatcher::from_system())
}

fn resolve_target_proxy_with(
    plan: &BackendProxyPlan,
    url: &url::Url,
    matcher: &SystemProxyMatcher,
) -> ResolvedProxyTarget {
    let domain_host = url
        .host_str()
        .map(|h| h.trim_matches(|c| c == '[' || c == ']'))
        .is_none_or(|h| h.parse::<std::net::IpAddr>().is_err());
    let system_hit = matches!(plan, BackendProxyPlan::System) && matcher.intercepts(url);
    let proxy_dns_unpinned =
        domain_host && (matches!(plan, BackendProxyPlan::Manual(_)) || system_hit);
    let client_plan = match plan {
        BackendProxyPlan::System if !system_hit && !cfg!(target_os = "macos") => {
            BackendProxyPlan::Direct
        }
        other => other.clone(),
    };
    ResolvedProxyTarget {
        client_plan,
        proxy_dns_unpinned,
    }
}

fn first_env(names: &[&str]) -> Option<String> {
    for name in names {
        if let Ok(val) = std::env::var(name) {
            return Some(val);
        }
    }
    None
}

fn parse_proxy_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = url::Url::parse(&candidate).ok()?;
    if !matches!(
        parsed.scheme(),
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) {
        return None;
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return None;
    }
    Some(trimmed.to_string())
}

fn parse_no_proxy(raw: &str) -> Vec<NoProxyEntry> {
    let mut out = Vec::new();
    for part in raw.split(',').map(str::trim) {
        if part.is_empty() {
            continue;
        }
        if part == "*" {
            out.push(NoProxyEntry::All);
            continue;
        }
        if let Some((ip_raw, prefix_raw)) = part.split_once('/') {
            if let (Ok(addr), Ok(prefix)) =
                (ip_raw.parse::<std::net::IpAddr>(), prefix_raw.parse::<u8>())
            {
                let max_prefix = if addr.is_ipv4() { 32 } else { 128 };
                if prefix <= max_prefix {
                    out.push(NoProxyEntry::Cidr { addr, prefix });
                }
            }
            // Invalid CIDR text is never treated as a hostname suffix.
            continue;
        }
        if let Ok(ip) = part.parse::<std::net::IpAddr>() {
            out.push(NoProxyEntry::Ip(ip));
        } else {
            out.push(NoProxyEntry::Domain(part.to_ascii_lowercase()));
        }
    }
    out
}

fn domain_matches_no_proxy(entry: &str, host_lower: &str) -> bool {
    let base = entry.strip_prefix('.').unwrap_or(entry);
    if base.is_empty() {
        return false;
    }
    host_lower == base
        || host_lower
            .strip_suffix(base)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn ip_in_cidr(addr: std::net::IpAddr, net: std::net::IpAddr, prefix: u8) -> bool {
    match (addr, net) {
        (std::net::IpAddr::V4(a), std::net::IpAddr::V4(n)) if prefix <= 32 => {
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(prefix))
            };
            (u32::from(a) & mask) == (u32::from(n) & mask)
        }
        (std::net::IpAddr::V6(a), std::net::IpAddr::V6(n)) if prefix <= 128 => {
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(prefix))
            };
            (u128::from(a) & mask) == (u128::from(n) & mask)
        }
        _ => false,
    }
}

/// Pure conversion of Windows `Internet Settings` values into raw OS proxy
/// `(http, https, no_proxy)` strings, matching hyper-util's `win::with_system`:
/// `ProxyEnable == 0` disables OS proxy; `ProxyOverride` turns `;` into `,` and
/// strips `*.` prefixes.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_os_proxy_parts(
    proxy_enable: u32,
    proxy_server: Option<String>,
    proxy_override: Option<String>,
) -> (Option<String>, Option<String>, Option<String>) {
    if proxy_enable == 0 {
        return (None, None, None);
    }
    let server = proxy_server.filter(|s| !s.trim().is_empty());
    let http = server.clone();
    let https = server;
    let no = proxy_override.map(|val| {
        val.split(';')
            .map(str::trim)
            .collect::<Vec<&str>>()
            .join(",")
            .replace("*.", "")
    });
    (http, https, no)
}

#[cfg(windows)]
fn read_windows_proxy() -> (Option<String>, Option<String>, Option<String>) {
    use std::ffi::c_void;

    const RRF_RT_REG_SZ: u32 = 0x0000_0002;
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
    // WinNT.h: HKEY_CURRENT_USER = (HKEY)(ULONG_PTR)((LONG)0x80000001)
    let hkcu: *mut c_void = (0x8000_0001u32 as i32 as isize) as *mut c_void;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            hkey: *mut c_void,
            lp_sub_key: *const u16,
            lp_value: *const u16,
            dw_flags: u32,
            pdw_type: *mut u32,
            pv_data: *mut c_void,
            pcb_data: *mut u32,
        ) -> i32;
    }

    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn reg_read_u32(hkey: *mut c_void, subkey: &str, value: &str) -> Option<u32> {
        let sub = wide_null(subkey);
        let name = wide_null(value);
        let mut out: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let rc = unsafe {
            RegGetValueW(
                hkey,
                sub.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                &mut out as *mut u32 as *mut c_void,
                &mut size,
            )
        };
        if rc == 0 {
            Some(out)
        } else {
            None
        }
    }

    fn reg_read_string(hkey: *mut c_void, subkey: &str, value: &str) -> Option<String> {
        let sub = wide_null(subkey);
        let name = wide_null(value);
        let mut size: u32 = 0;
        let rc = unsafe {
            RegGetValueW(
                hkey,
                sub.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if rc != 0 || size == 0 || size > 1_048_576 {
            return None;
        }
        let units = ((size as usize).saturating_add(1) / 2).max(1);
        let mut buf = vec![0u16; units];
        let mut cap = (buf.len() * 2) as u32;
        let rc = unsafe {
            RegGetValueW(
                hkey,
                sub.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut c_void,
                &mut cap,
            )
        };
        if rc != 0 {
            return None;
        }
        let valid_units = (cap as usize / 2).min(buf.len());
        let slice = &buf[..valid_units];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Some(String::from_utf16_lossy(&slice[..end]))
    }

    const SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings";
    let enable = reg_read_u32(hkcu, SUBKEY, "ProxyEnable").unwrap_or(0);
    let server = reg_read_string(hkcu, SUBKEY, "ProxyServer");
    let over = reg_read_string(hkcu, SUBKEY, "ProxyOverride");
    windows_os_proxy_parts(enable, server, over)
}

/// The feature flags wry passes by default; must be preserved when we supply
/// our own browser arguments or those mitigations silently disappear.
const DEFAULT_WRY_FEATURES: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection";

/// The WebView2 `additional_browser_args` string for the given proxy config.
/// Returns `None` for `System` (follow OS default); `Off` returns
/// `--no-proxy-server`; invalid `Manual` fails CLOSED by pointing at the local
/// discard port `127.0.0.1:9` (never direct / system proxy).
pub fn webview_args(proxy: &ProxySettings) -> Option<String> {
    match proxy.mode {
        ProxyMode::System => None,
        ProxyMode::Off => Some(format!("--no-proxy-server {}", DEFAULT_WRY_FEATURES)),
        ProxyMode::Manual => match manual_proxy_url(proxy) {
            // `manual_proxy_url` validates scheme/host/port and produces a
            // canonical `scheme://host:port` safe to interpolate into the
            // Chromium switch (no userinfo, path, flags or control chars).
            // No bypass list: Chromium already bypasses the proxy for loopback
            // implicitly. `<-loopback>` would REMOVE that bypass (forcing
            // localhost through the proxy — the mitm-proxy trick), which broke
            // every local dev server / the built-in MCP server under Manual.
            Ok(url) => Some(format!("--proxy-server={} {}", url, DEFAULT_WRY_FEATURES)),
            Err(e) => {
                log::warn!(
                    "invalid manual proxy config ({e}) — failing closed to local discard proxy 127.0.0.1:9 (never system/direct)"
                );
                // Fail closed: point Chromium at the local discard port
                // 127.0.0.1:9 (nothing serving there → immediate connection
                // refused) so external page traffic FAILS instead of leaking
                // straight to the internet or the OS system proxy while Settings
                // still says Manual. Loopback itself stays implicitly bypassed
                // by Chromium, matching backend loopback behavior.
                Some(format!(
                    "--proxy-server=127.0.0.1:9 {}",
                    DEFAULT_WRY_FEATURES
                ))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy(mode: ProxyMode, scheme: &str, host: &str, port: u16) -> ProxySettings {
        ProxySettings {
            mode,
            scheme: scheme.to_string(),
            host: host.to_string(),
            port,
        }
    }

    #[test]
    fn system_needs_no_args() {
        assert_eq!(
            webview_args(&proxy(ProxyMode::System, "http", "127.0.0.1", 7890)),
            None
        );
    }

    #[test]
    fn off_disables_proxy_and_keeps_wry_flags() {
        let args = webview_args(&proxy(ProxyMode::Off, "http", "", 0)).unwrap();
        assert!(args.contains("--no-proxy-server"));
        assert!(args.contains("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection"));
    }

    #[test]
    fn manual_builds_proxy_server_switch() {
        let args = webview_args(&proxy(ProxyMode::Manual, "http", "127.0.0.1", 7890)).unwrap();
        assert!(args.contains("--proxy-server=http://127.0.0.1:7890"));
        assert!(
            !args.contains("--proxy-bypass-list"),
            "`<-loopback>` would REMOVE Chromium's implicit loopback bypass and force \
             localhost through the proxy"
        );
        assert!(args.contains("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection"));
    }

    #[test]
    fn socks5_scheme_is_preserved() {
        let args = webview_args(&proxy(ProxyMode::Manual, "socks5", "192.168.1.2", 1080)).unwrap();
        assert!(args.contains("--proxy-server=socks5://192.168.1.2:1080"));
    }

    #[test]
    fn invalid_manual_fails_closed_to_discard_proxy_not_system_or_direct() {
        for p in [
            proxy(ProxyMode::Manual, "http", "", 7890),
            proxy(ProxyMode::Manual, "http", "  ", 0),
            proxy(ProxyMode::Manual, "http", "bad host", 7890),
            proxy(ProxyMode::Manual, "http", "127.0.0.1:7890", 7890),
            proxy(ProxyMode::Manual, "ftp", "127.0.0.1", 2121),
            proxy(ProxyMode::Manual, "http", "127.0.0.1", 0),
        ] {
            let args = webview_args(&p).expect("invalid Manual must return fail-closed args");
            assert!(
                args.contains("--proxy-server=127.0.0.1:9"),
                "routes to non-routable local discard proxy: {args}"
            );
            assert!(
                !args.contains("--no-proxy-server"),
                "must never disable proxy (direct leak): {args}"
            );
            assert!(
                args.contains(DEFAULT_WRY_FEATURES),
                "keeps wry flags: {args}"
            );
        }
        // Valid Manual still uses its own proxy, and Off still disables proxy.
        let ok = webview_args(&proxy(ProxyMode::Manual, "http", "127.0.0.1", 7890)).unwrap();
        assert!(ok.contains("--proxy-server=http://127.0.0.1:7890"));
        let off = webview_args(&proxy(ProxyMode::Off, "http", "", 0)).unwrap();
        assert!(off.contains("--no-proxy-server") && !off.contains("127.0.0.1:9"));
    }

    #[test]
    fn manual_proxy_url_normalizes_scheme_host_and_ipv6() {
        assert_eq!(
            manual_proxy_url(&proxy(ProxyMode::Manual, "HTTP", " Example.COM ", 8080)).unwrap(),
            "http://example.com:8080"
        );
        assert_eq!(
            manual_proxy_url(&proxy(ProxyMode::Manual, "socks5", "127.0.0.1", 1080)).unwrap(),
            "socks5://127.0.0.1:1080"
        );
        assert_eq!(
            manual_proxy_url(&proxy(ProxyMode::Manual, "https", "::1", 8443)).unwrap(),
            "https://[::1]:8443"
        );
        assert_eq!(
            manual_proxy_url(&proxy(ProxyMode::Manual, "https", "[::1]", 8443)).unwrap(),
            "https://[::1]:8443"
        );
        assert_eq!(
            manual_proxy_url(&proxy(ProxyMode::Manual, "", "127.0.0.1", 7890)).unwrap(),
            "http://127.0.0.1:7890"
        );
    }

    #[test]
    fn manual_proxy_url_rejects_injection_and_unsafe_values_without_panicking() {
        for bad_host in [
            "127.0.0.1:7890",
            "host:7890",
            "host/path",
            "user@host",
            "host --no-proxy-server",
            "host\nProxy-Authorization: x",
            "host\r\n",
            "",
            "   ",
            "[::1]:1080",
        ] {
            let p = proxy(ProxyMode::Manual, "http", bad_host, 7890);
            assert!(manual_proxy_url(&p).is_err(), "must reject {bad_host:?}");
        }
        assert!(manual_proxy_url(&proxy(ProxyMode::Manual, "http", "127.0.0.1", 0)).is_err());
        assert!(manual_proxy_url(&proxy(ProxyMode::Manual, "ftp", "127.0.0.1", 2121)).is_err());
        assert!(manual_proxy_url(&proxy(ProxyMode::Manual, "javascript", "h", 1)).is_err());
    }

    #[test]
    fn backend_plan_loopback_always_direct_in_every_mode() {
        for mode in [ProxyMode::System, ProxyMode::Off, ProxyMode::Manual] {
            let p = proxy(mode, "http", "10.0.0.1", 8080);
            assert_eq!(
                backend_proxy_plan(&p, true),
                Ok(BackendProxyPlan::Direct),
                "{mode:?} loopback must bypass proxy"
            );
        }
        // Loopback bypass is by design, so an invalid Manual config still lets
        // local loopback requests bypass (while non-loopback fails closed).
        let bad_manual = proxy(ProxyMode::Manual, "http", "bad host", 7890);
        assert_eq!(
            backend_proxy_plan(&bad_manual, true),
            Ok(BackendProxyPlan::Direct)
        );
        assert!(backend_proxy_plan(&bad_manual, false).is_err());
    }

    #[test]
    fn backend_plan_off_is_direct_and_system_is_system_and_manual_is_explicit() {
        assert_eq!(
            backend_proxy_plan(&proxy(ProxyMode::Off, "http", "10.0.0.1", 7890), false),
            Ok(BackendProxyPlan::Direct)
        );
        assert_eq!(
            backend_proxy_plan(&proxy(ProxyMode::System, "http", "10.0.0.1", 7890), false),
            Ok(BackendProxyPlan::System)
        );
        assert_eq!(
            backend_proxy_plan(&proxy(ProxyMode::Manual, "http", "10.0.0.1", 7890), false),
            Ok(BackendProxyPlan::Manual("http://10.0.0.1:7890".into()))
        );
        // Invalid Manual fails closed with Err — NEVER direct or system proxy.
        for bad in [
            proxy(ProxyMode::Manual, "http", "bad host", 7890),
            proxy(ProxyMode::Manual, "http", "10.0.0.1", 0),
            proxy(ProxyMode::Manual, "ftp", "10.0.0.1", 2121),
        ] {
            assert!(backend_proxy_plan(&bad, false).is_err());
        }
    }

    #[test]
    fn proxy_dns_pin_effective_only_for_direct_plan() {
        assert!(proxy_dns_pin_effective(&BackendProxyPlan::Direct));
        assert!(!proxy_dns_pin_effective(&BackendProxyPlan::System));
        assert!(!proxy_dns_pin_effective(&BackendProxyPlan::Manual(
            "http://127.0.0.1:7890".into()
        )));
        assert!(!proxy_dns_pin_effective(&BackendProxyPlan::Manual(
            "socks5://127.0.0.1:1080".into()
        )));
        // backend_proxy_plan maps loopback and Off to Direct (pin effective).
        assert_eq!(
            backend_proxy_plan(&proxy(ProxyMode::System, "http", "", 0), true)
                .map(|p| proxy_dns_pin_effective(&p)),
            Ok(true)
        );
    }

    #[test]
    fn system_proxy_no_hit_maps_to_direct_and_manual_domain_is_unpinned() {
        // Pure matcher snapshot with NO env and NO OS proxy: process env and
        // the machine's real registry are never touched by these tests.
        let no_proxy = SystemProxyMatcher::from_parts("", "", "", "", false);
        let https_domain = url::Url::parse("https://example.com/path").unwrap();
        let http_domain = url::Url::parse("http://example.com/path").unwrap();
        assert!(!no_proxy.intercepts(&https_domain));
        assert!(!no_proxy.intercepts(&http_domain));

        let resolved_sys =
            resolve_target_proxy_with(&BackendProxyPlan::System, &https_domain, &no_proxy);
        assert!(!resolved_sys.proxy_dns_unpinned);
        if !cfg!(target_os = "macos") {
            assert_eq!(resolved_sys.client_plan, BackendProxyPlan::Direct);
            assert!(proxy_dns_pin_effective(&resolved_sys.client_plan));
        }

        // Manual explicit proxy is NOT treated as unpinned System even when the
        // system matcher itself is empty.
        let manual = BackendProxyPlan::Manual("http://127.0.0.1:7890".into());
        let resolved_manual = resolve_target_proxy_with(&manual, &https_domain, &no_proxy);
        assert_eq!(resolved_manual.client_plan, manual);
        assert!(resolved_manual.proxy_dns_unpinned);
        assert!(!proxy_dns_pin_effective(&resolved_manual.client_plan));

        // Literal IP targets never require proxy-side DNS resolution.
        for lit in [
            "https://93.184.216.34/",
            "https://[2606:2800:220:1:248:1893:25c8:1946]/",
        ] {
            let u = url::Url::parse(lit).unwrap();
            for p in [
                BackendProxyPlan::Direct,
                BackendProxyPlan::System,
                manual.clone(),
            ] {
                assert!(!resolve_target_proxy_with(&p, &u, &no_proxy).proxy_dns_unpinned);
            }
        }

        // Intercepted System domain IS proxy-DNS resolved (unpinned), while an
        // NO_PROXY-exempted domain routes Direct with effective pin.
        let sys_proxy = SystemProxyMatcher::from_parts(
            "http://127.0.0.1:7890",
            "http://127.0.0.1:7890",
            "",
            "bypass.example.com",
            false,
        );
        let intercepted =
            resolve_target_proxy_with(&BackendProxyPlan::System, &https_domain, &sys_proxy);
        assert_eq!(intercepted.client_plan, BackendProxyPlan::System);
        assert!(intercepted.proxy_dns_unpinned);
        let exempt_u = url::Url::parse("https://bypass.example.com/x").unwrap();
        let exempt = resolve_target_proxy_with(&BackendProxyPlan::System, &exempt_u, &sys_proxy);
        assert!(!exempt.proxy_dns_unpinned);
        assert_eq!(exempt.client_plan, resolved_sys.client_plan);
    }

    #[test]
    fn system_proxy_matcher_env_os_no_proxy_cidr_and_cgi_rules() {
        // Env string present -> OS proxy does not override it; env https absent
        // -> OS ProxyServer fills https (hyper-util `win::with_system` semantics).
        let merged = SystemProxyMatcher::from_merged_env_and_os(
            Some("http://env-http:8080"),
            None,
            None,
            None,
            Some("os-proxy:7890"),
            Some("os-proxy:7890"),
            Some("os-bypass.test"),
        );
        assert!(merged.intercepts(&url::Url::parse("http://anything.test/").unwrap()));
        assert!(merged.intercepts(&url::Url::parse("https://anything.test/").unwrap()));
        assert!(!merged.intercepts(&url::Url::parse("https://sub.os-bypass.test/").unwrap()));
        // Suffix without a dot boundary is NOT bypassed (falls through to proxy).
        assert!(merged.intercepts(&url::Url::parse("https://notos-bypass.test/").unwrap()));

        // ALL_PROXY fallback covers both schemes; explicit scheme proxy wins.
        let all = SystemProxyMatcher::from_parts(
            "",
            "socks5://127.0.0.1:1081",
            "socks5://127.0.0.1:1080",
            "",
            false,
        );
        assert!(all.intercepts(&url::Url::parse("http://example.com/").unwrap()));
        assert!(all.intercepts(&url::Url::parse("https://example.com/").unwrap()));
        let only_http = SystemProxyMatcher::from_parts("127.0.0.1:8080", "", "", "", false);
        assert!(only_http.intercepts(&url::Url::parse("http://example.com/").unwrap()));
        assert!(!only_http.intercepts(&url::Url::parse("https://example.com/").unwrap()));

        // NO_PROXY domain boundary, leading dot, `*`, IPv6 literal and CIDR.
        let no = SystemProxyMatcher::from_parts(
            "http://p:1",
            "http://p:1",
            "",
            ".example.com, exact.test, 10.0.0.0/8, ::1, 2001:db8::/32",
            false,
        );
        for bypass in [
            "http://example.com/",
            "http://a.b.example.com/",
            "http://exact.test/",
            "http://sub.exact.test/",
            "http://10.1.2.3/",
            "http://[::1]:8080/",
            "http://[2001:db8::42]/",
        ] {
            assert!(
                !no.intercepts(&url::Url::parse(bypass).unwrap()),
                "{bypass} should bypass"
            );
        }
        for intercepted in [
            "http://badexample.com/",
            "http://notexact.test/",
            "http://11.0.0.1/",
            "http://[2001:db9::1]/",
        ] {
            assert!(
                no.intercepts(&url::Url::parse(intercepted).unwrap()),
                "{intercepted} should use proxy"
            );
        }
        let star = SystemProxyMatcher::from_parts("http://p:1", "http://p:1", "", "*", false);
        assert!(!star.intercepts(&url::Url::parse("https://example.com/").unwrap()));

        // CGI mode disables all proxies even when env values exist.
        let cgi =
            SystemProxyMatcher::from_parts("http://p:1", "http://p:1", "http://p:1", "", true);
        assert!(!cgi.intercepts(&url::Url::parse("https://example.com/").unwrap()));

        // Invalid proxy strings are ignored, not treated as a working proxy.
        let invalid = SystemProxyMatcher::from_parts("not a url", "ftp://p:21", "", "", false);
        assert!(!invalid.intercepts(&url::Url::parse("http://example.com/").unwrap()));
        assert!(!invalid.intercepts(&url::Url::parse("https://example.com/").unwrap()));
    }

    #[test]
    fn windows_os_proxy_parts_pure_rules() {
        assert_eq!(
            windows_os_proxy_parts(0, Some("p:1".into()), Some("a.test".into())),
            (None, None, None)
        );
        assert_eq!(
            windows_os_proxy_parts(
                1,
                Some("proxy.local:8080".into()),
                Some("*.local; 10.0.0.0/8".into())
            ),
            (
                Some("proxy.local:8080".into()),
                Some("proxy.local:8080".into()),
                Some("local,10.0.0.0/8".into())
            )
        );
        assert_eq!(windows_os_proxy_parts(1, None, None), (None, None, None));
    }

    #[test]
    fn proxy_fingerprint_changes_on_every_manual_field_and_normalizes_case() {
        let base = proxy(ProxyMode::Manual, "HTTP", "Example.com", 7890);
        let fp = proxy_fingerprint(&base);
        assert_eq!(
            fp,
            proxy_fingerprint(&proxy(ProxyMode::Manual, "http", "example.COM", 7890)),
            "case/whitespace normalization keeps equivalent configs sharing a client"
        );
        assert_ne!(
            fp,
            proxy_fingerprint(&proxy(ProxyMode::Manual, "https", "example.com", 7890))
        );
        assert_ne!(
            fp,
            proxy_fingerprint(&proxy(ProxyMode::Manual, "http", "other.com", 7890))
        );
        assert_ne!(
            fp,
            proxy_fingerprint(&proxy(ProxyMode::Manual, "http", "example.com", 7891))
        );
        assert_ne!(
            fp,
            proxy_fingerprint(&proxy(ProxyMode::Off, "http", "example.com", 7890))
        );
    }
}
