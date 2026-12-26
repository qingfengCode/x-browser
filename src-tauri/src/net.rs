//! Shared, proxy-aware, connection-pooled HTTP clients.
//!
//! Backend HTTP traffic (LLM, agent `curl`/`download`/`page_source`, external
//! MCP client transports) follows the user's `Settings.proxy`:
//! - `Manual`: explicit `reqwest::Proxy` for non-loopback URLs; loopback bypasses.
//! - `Off`: explicit `.no_proxy()` (ignores OS proxy AND `HTTP_PROXY` env vars).
//! - `System`: reqwest system/env proxy for non-loopback; `.no_proxy()` for loopback
//!   so local Ollama / vLLM prompts and auth headers never leave the machine.
//!
//! Clients are cached by `(proxy fingerprint, proxy plan, loopback, timeout,
//! no_redirect)` in a bounded pool. Changing `Manual`/`Off` settings therefore
//! rebuilds on the very next request. `System` mode reads OS/environment proxy
//! state only inside `Client::build`, so `System` cache entries also carry a
//! short TTL (`SYSTEM_PROXY_TTL`): toggling Clash/VPN/system proxy mid-session
//! recovers automatically without restarting the app. In-flight holders keep
//! their `Arc<Client>` even when the pool evicts or rebuilds an entry.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Once, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tauri::Manager;

use crate::proxy::{backend_proxy_plan, proxy_fingerprint, BackendProxyPlan};
use crate::storage::{ProxySettings, SettingsState};

/// How long a `System`-mode client is reused before rebuilding to re-read OS
/// and environment proxy settings (15–30 s window: fast recovery, not a
/// per-request rebuild).
const SYSTEM_PROXY_TTL: Duration = Duration::from_secs(20);
/// Upper bound on cached clients so many distinct timeouts / settings can't
/// accumulate connection pools forever.
const MAX_CACHED_CLIENTS: usize = 64;

/// Install rustls's `ring` CryptoProvider once before any reqwest rustls client
/// is built (`rustls-no-provider` has no built-in default provider). Ignores an
/// already-installed provider (e.g. installed earlier by MCP setup).
pub(crate) fn ensure_crypto_provider() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

static SHARED: LazyLock<reqwest::Client> = LazyLock::new(|| {
    ensure_crypto_provider();
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()
        .expect("shared HTTP client init")
});

static SHARED_NO_PROXY: LazyLock<reqwest::Client> = LazyLock::new(|| {
    ensure_crypto_provider();
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .no_proxy()
        .build()
        .expect("shared no-proxy HTTP client init")
});

/// Legacy pooled default client (system/env proxy honored, 15s connect timeout).
/// New backend callers should use [`client_for_request`] so `Manual`/`Off` apply.
pub fn client() -> &'static reqwest::Client {
    &SHARED
}

/// Legacy pooled no-proxy client. New backend callers should use
/// [`client_for_request`] so `Manual`/`Off` apply.
pub fn client_no_proxy() -> &'static reqwest::Client {
    &SHARED_NO_PROXY
}

/// Legacy loopback-aware pooled client. New backend callers should use
/// [`client_for_request`] so `Manual`/`Off` apply.
pub fn client_for(url: &str) -> &'static reqwest::Client {
    if is_loopback_url(url) {
        &SHARED_NO_PROXY
    } else {
        &SHARED
    }
}

/// True when `host` is a loopback IP (`127.0.0.0/8`, `::1`, IPv4-mapped loopback)
/// or `localhost` (case-insensitive, optional trailing dot, or `*.localhost`).
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let h = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    if let Ok(v4) = h.parse::<std::net::Ipv4Addr>() {
        return v4.is_loopback();
    }
    if let Ok(v6) = h.parse::<std::net::Ipv6Addr>() {
        return v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback());
    }
    false
}

/// Whether a URL's authority targets loopback (`127.0.0.0/8`, `::1`, `localhost`).
/// Self-contained (does not depend on MCP client helpers).
pub fn is_loopback_url(url: &str) -> bool {
    url::Url::parse(url.trim())
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .is_some_and(|h| is_loopback_host(&h))
}

static APP_HANDLE: OnceLock<tauri::AppHandle> = OnceLock::new();

/// Remember the app handle so call sites whose public signatures predate proxy
/// support (e.g. `llm::openai::chat(provider, req)` called via
/// `chat_with_provider`) can still read `SettingsState.proxy` per request.
pub fn note_app_handle(app: &tauri::AppHandle) {
    let _ = APP_HANDLE.set(app.clone());
}

/// The remembered app handle, if any Tauri surface has already run.
pub(crate) fn current_app_handle() -> Option<tauri::AppHandle> {
    APP_HANDLE.get().cloned()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ClientKey {
    fingerprint: String,
    plan: BackendProxyPlan,
    loopback: bool,
    timeout: Duration,
    no_redirect: bool,
}

struct CachedClient {
    client: Arc<reqwest::Client>,
    created: Instant,
    is_system: bool,
}

static CLIENT_CACHE: LazyLock<Mutex<HashMap<ClientKey, CachedClient>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Pure TTL predicate. Only `System` mode auto-detects proxies at build time and
/// therefore expires by time; `Manual`/`Direct` clients never read system/env
/// proxies and only change when their fingerprint key changes (immediate effect).
fn entry_fresh(is_system: bool, created: Instant, now: Instant) -> bool {
    !is_system || now.saturating_duration_since(created) < SYSTEM_PROXY_TTL
}

fn proxy_from_app(app: &tauri::AppHandle) -> ProxySettings {
    app.try_state::<SettingsState>()
        .map(|s| s.0.lock().proxy.clone())
        .unwrap_or_default()
}

/// Build a pooled client for `url` honoring current proxy settings.
///
/// - `app = Some`: reads `SettingsState.proxy` on every call (not frozen in a
///   static), so proxy setting edits apply on the next request.
/// - `app = None`: uses `ProxySettings::default()` (`System`).
/// - Loopback targets (`127.0.0.0/8`, `::1`, `localhost`) always get `.no_proxy()`.
/// - `timeout` configures the client's connect timeout (capped at 15 s) and
///   idle read timeout (`read_timeout` resets on received bytes, so streaming
///   responses are only cut when stalled, never mid-stream on a healthy reply).
///   Callers needing an overall non-streaming deadline also set `.timeout(...)`
///   on their `RequestBuilder`. Never panics: build failure degrades to a direct
///   client and logs a warning.
pub fn client_for_request(
    app: Option<&tauri::AppHandle>,
    url: &str,
    timeout: Duration,
) -> Arc<reqwest::Client> {
    client_for_request_opts(app, url, timeout, false)
}

/// `client_for_request` variant for callers that validate redirect hops by
/// hand (`redirect::Policy::none()`, e.g. `page_source` SSRF redirect guard).
pub(crate) fn no_redirect_client_for_request(
    app: Option<&tauri::AppHandle>,
    url: &str,
    timeout: Duration,
) -> Arc<reqwest::Client> {
    client_for_request_opts(app, url, timeout, true)
}

fn client_for_request_opts(
    app: Option<&tauri::AppHandle>,
    url: &str,
    timeout: Duration,
    no_redirect: bool,
) -> Arc<reqwest::Client> {
    if let Some(app) = app {
        note_app_handle(app);
    }
    let proxy = app.map(proxy_from_app).unwrap_or_default();
    client_for_proxy(&proxy, url, timeout, no_redirect)
}

/// Explicit-proxy-settings variant of `client_for_request`, also unit-testable
/// without a running Tauri `AppHandle`.
fn client_for_proxy(
    proxy: &ProxySettings,
    url: &str,
    timeout: Duration,
    no_redirect: bool,
) -> Arc<reqwest::Client> {
    ensure_crypto_provider();
    let loopback = is_loopback_url(url);
    let plan = backend_proxy_plan(proxy, loopback);
    let key = ClientKey {
        fingerprint: proxy_fingerprint(proxy),
        plan: plan.clone(),
        loopback,
        timeout,
        no_redirect,
    };
    log::trace!(
        "net client cache lookup: fp={} plan={:?} loopback={} timeout={:?} no_redirect={}",
        key.fingerprint,
        key.plan,
        key.loopback,
        key.timeout,
        key.no_redirect
    );
    let now = Instant::now();
    {
        let mut map = CLIENT_CACHE.lock();
        if let Some(entry) = map.get(&key) {
            if entry_fresh(entry.is_system, entry.created, now) {
                return entry.client.clone();
            }
        }
        // Drop expired entries (bounded churn when `System` TTL lapses).
        map.retain(|_, e| entry_fresh(e.is_system, e.created, now));
    }

    // Build outside the lock: `Client::build` resolves system proxy config and
    // allocates pools; holding the global lock across it is unnecessary. A
    // concurrent duplicate build is harmless (last insert wins, both work).
    let client = build_client(&plan, timeout, no_redirect);

    let mut map = CLIENT_CACHE.lock();
    if map.len() >= MAX_CACHED_CLIENTS && !map.contains_key(&key) {
        // Evict oldest entries first so hot pools survive.
        let mut by_age: Vec<(Instant, ClientKey)> =
            map.iter().map(|(k, v)| (v.created, k.clone())).collect();
        by_age.sort_by_key(|(created, _)| *created);
        let evict = (MAX_CACHED_CLIENTS / 2).max(1);
        for (_, k) in by_age.into_iter().take(evict) {
            map.remove(&k);
        }
    }
    map.insert(
        key,
        CachedClient {
            client: client.clone(),
            created: now,
            is_system: matches!(plan, BackendProxyPlan::System),
        },
    );
    client
}

fn build_client(
    plan: &BackendProxyPlan,
    timeout: Duration,
    no_redirect: bool,
) -> Arc<reqwest::Client> {
    ensure_crypto_provider();
    let timeout = if timeout.is_zero() {
        Duration::from_secs(15)
    } else {
        timeout
    };
    let connect_timeout = timeout.min(Duration::from_secs(15));
    let mut builder = reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .read_timeout(timeout);
    if no_redirect {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    match plan {
        // `.no_proxy()` clears explicit proxies AND disables `auto_sys_proxy`
        // (so neither OS proxy nor HTTP_PROXY/HTTPS_PROXY env vars apply).
        BackendProxyPlan::Direct => builder = builder.no_proxy(),
        // Keep `auto_sys_proxy = true` so reqwest's `Matcher::from_system()`
        // applies OS proxy + env vars.
        BackendProxyPlan::System => {}
        BackendProxyPlan::Manual(url) => match reqwest::Proxy::all(url.as_str()) {
            // `.proxy(...)` also disables `auto_sys_proxy`, so ONLY this manual
            // proxy is used for non-loopback targets (loopback already routed
            // to `Direct` by `backend_proxy_plan`).
            Ok(p) => builder = builder.proxy(p),
            Err(e) => {
                log::warn!("invalid manual proxy URL ({e}) — using direct connection");
                builder = builder.no_proxy();
            }
        },
    }
    match builder.build() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            log::warn!("HTTP client build failed ({e}) — falling back to direct client");
            reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(connect_timeout)
                .build()
                .map(Arc::new)
                .unwrap_or_else(|_| Arc::new(reqwest::Client::new()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::ProxyMode;

    fn proxy(mode: ProxyMode, scheme: &str, host: &str, port: u16) -> ProxySettings {
        ProxySettings {
            mode,
            scheme: scheme.to_string(),
            host: host.to_string(),
            port,
        }
    }

    #[test]
    fn loopback_detection_covers_ip_localhost_ipv6_and_rejects_lookalikes() {
        for u in [
            "http://127.0.0.1:11434/v1/chat/completions",
            "http://127.250.1.9/",
            "http://localhost:8080/v1",
            "http://LOCALHOST./v1",
            "http://sub.localhost/v1",
            "http://[::1]:3000/v1",
            "http://[::ffff:127.0.0.1]:8080/",
        ] {
            assert!(is_loopback_url(u), "{u} should be loopback");
        }
        for u in [
            "https://example.com/",
            "http://128.0.0.1/",
            "http://126.255.255.255/",
            "http://127.0.0.1.example.com/",
            "http://localhost.example.com/",
            "not a url",
            "",
        ] {
            assert!(!is_loopback_url(u), "{u} should NOT be loopback");
        }
    }

    #[test]
    fn system_ttl_expires_but_manual_and_direct_do_not_time_expire() {
        let t0 = Instant::now();
        assert!(entry_fresh(true, t0, t0 + Duration::from_secs(19)));
        assert!(!entry_fresh(true, t0, t0 + SYSTEM_PROXY_TTL));
        assert!(!entry_fresh(true, t0, t0 + Duration::from_secs(60)));
        // Manual/Off loopback entries ignore time (only key changes rebuild them).
        assert!(entry_fresh(false, t0, t0 + Duration::from_secs(3600)));
        // Clock anomaly (monotonic `saturating_duration_since`) never panics.
        assert!(entry_fresh(true, t0 + Duration::from_secs(60), t0));
    }

    #[test]
    fn proxy_change_rebuilds_immediately_and_identical_config_reuses_arc() {
        let u = "https://api.example.com/v1/chat/completions";
        let timeout = Duration::from_secs(37);
        let p1 = proxy(ProxyMode::Manual, "http", "proxy-one.test", 7890);
        let p2 = proxy(ProxyMode::Manual, "http", "proxy-two.test", 7890);

        let a1 = client_for_proxy(&p1, u, timeout, false);
        let a2 = client_for_proxy(&p1, u, timeout, false);
        assert!(
            Arc::ptr_eq(&a1, &a2),
            "identical settings hit the same cached client"
        );

        // Changing Manual host/port or switching to Off returns a NEW Arc on
        // the very next call (old Arc stays valid for in-flight users).
        let b = client_for_proxy(&p2, u, timeout, false);
        assert!(
            !Arc::ptr_eq(&a1, &b),
            "Manual host change must rebuild immediately"
        );
        let off = client_for_proxy(&proxy(ProxyMode::Off, "http", "", 0), u, timeout, false);
        assert!(!Arc::ptr_eq(&a1, &off));

        // Loopback gets the Direct plan (shared with Off) and a distinct cache
        // entry from non-loopback Manual.
        let loop1 = client_for_proxy(&p1, "http://127.0.0.1:11434/v1", timeout, false);
        let loop2 = client_for_proxy(&p1, "http://localhost:11434/v1", timeout, false);
        // loopback URL differs only in host text, cache key has plan+loopback not URL.
        assert!(Arc::ptr_eq(&loop1, &loop2));

        // `no_redirect` and `timeout` participate in the cache key.
        let no_redir = client_for_proxy(&p1, u, timeout, true);
        assert!(!Arc::ptr_eq(&a1, &no_redir));
        let other_timeout = client_for_proxy(&p1, u, Duration::from_secs(99), false);
        assert!(!Arc::ptr_eq(&a1, &other_timeout));
    }

    #[test]
    fn client_for_request_public_contract_handles_none_and_real_builder_paths() {
        // app = None uses ProxySettings::default() (System) and never panics,
        // including loopback (bypasses proxy) and Manual URL parsing in builder.
        let c1 = client_for_request(None, "http://127.0.0.1:9/probe", Duration::from_secs(5));
        let c2 = client_for_request(None, "http://127.0.0.1:9/probe", Duration::from_secs(5));
        assert!(Arc::ptr_eq(&c1, &c2));

        // Directly build the three plans' clients (build-time correctness of
        // reqwest 0.13 builder API incl. rustls ring provider, no network I/O).
        let _ = build_client(&BackendProxyPlan::Direct, Duration::from_secs(5), false);
        let _ = build_client(&BackendProxyPlan::System, Duration::from_secs(5), false);
        let _ = build_client(
            &BackendProxyPlan::Manual("socks5://127.0.0.1:1080".into()),
            Duration::from_secs(5),
            true,
        );
    }
}
