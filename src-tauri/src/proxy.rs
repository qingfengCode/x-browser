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
