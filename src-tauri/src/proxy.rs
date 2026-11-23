//! Browser proxy configuration for WebView2 tabs.
//!
//! WebView2 fixes the proxy at webview *creation* time via Chromium's
//! `--proxy-server` switch, so the settings here only affect tabs opened
//! after the config was saved (`create_tab_inner` reads them per tab).
//!
//! Note: wry always passes `--disable-features=msWebOOUI,msPdfOOUI,
//! msSmartScreenProtection` unless `additional_browser_args` is set, so any
//! args we produce must re-include them (see `DEFAULT_WRY_FEATURES`).

use crate::storage::config::{ProxyMode, ProxySettings};

/// The feature flags wry passes by default; must be preserved when we supply
/// our own browser arguments or those mitigations silently disappear.
const DEFAULT_WRY_FEATURES: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection";

/// The WebView2 `additional_browser_args` string for the given proxy config.
/// Returns `None` when no extra args are needed (follow system default).
pub fn webview_args(proxy: &ProxySettings) -> Option<String> {
    match proxy.mode {
        ProxyMode::System => None,
        ProxyMode::Off => Some(format!("--no-proxy-server {}", DEFAULT_WRY_FEATURES)),
        ProxyMode::Manual => {
            let host = proxy.host.trim();
            if host.is_empty() || proxy.port == 0 {
                // Invalid config — fall back to the system default rather than
                // breaking browsing with a malformed proxy switch.
                return None;
            }
            // The host is interpolated into a Chromium command-line switch:
            // it must be a real host (IP / domain). Anything else (paths,
            // spaces, stray flags) would corrupt the browser argument list or
            // silently misroute traffic.
            let host = match url::Host::parse(host) {
                // `Host::parse` accepts both "::1" and "[::1]" for Ipv6 while
                // the original string may already carry brackets — wrap the
                // BARE address, or the switch becomes
                // --proxy-server=http://[[::1]]:port which Chromium can't parse.
                Ok(url::Host::Ipv6(_)) => {
                    format!("[{}]", host.trim_matches(|c| c == '[' || c == ']'))
                }
                Ok(_) => host.to_string(),
                Err(_) => {
                    log::warn!("invalid manual proxy host {:?} — ignoring proxy config", host);
                    return None;
                }
            };
            // Only http / https / socks5 are meaningful to Chromium; anything
            // else (empty, typo'd) degrades to http.
            let scheme = if proxy.scheme.eq_ignore_ascii_case("socks5") {
                "socks5"
            } else if proxy.scheme.eq_ignore_ascii_case("https") {
                "https"
            } else {
                "http"
            };
            // No bypass list: Chromium already bypasses the proxy for loopback
            // implicitly. `<-loopback>` would REMOVE that bypass (forcing
            // localhost through the proxy — the mitm-proxy trick), which broke
            // every local dev server / the built-in MCP server under Manual.
            Some(format!(
                "--proxy-server={}://{}:{} {}",
                scheme, host, proxy.port, DEFAULT_WRY_FEATURES
            ))
        }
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
        assert_eq!(webview_args(&proxy(ProxyMode::System, "http", "127.0.0.1", 7890)), None);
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
    fn invalid_manual_falls_back_to_system() {
        assert_eq!(webview_args(&proxy(ProxyMode::Manual, "http", "", 7890)), None);
        assert_eq!(webview_args(&proxy(ProxyMode::Manual, "http", "  ", 0)), None);
    }
}
