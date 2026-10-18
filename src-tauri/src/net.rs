//! Shared, connection-pooled HTTP clients.
//!
//! Building a `reqwest::Client` per request pays a fresh TCP+TLS handshake
//! every call — for a 200-step agent run that is hundreds of handshakes (and
//! no keep-alive) for nothing. These statics pool connections process-wide;
//! per-request budgets (timeouts) go on the request builder, which overrides
//! the client-level default. Loopback targets get the no-proxy client (a
//! system/environment proxy cannot reach the machine's own services).

use std::sync::LazyLock;
use std::time::Duration;

static SHARED: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()
        .expect("shared HTTP client init")
});

static SHARED_NO_PROXY: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .no_proxy()
        .build()
        .expect("shared no-proxy HTTP client init")
});

/// The pooled default client (system proxy honored, 15s connect timeout).
pub fn client() -> &'static reqwest::Client {
    &SHARED
}

/// The pooled client for loopback targets (proxy bypassed).
pub fn client_no_proxy() -> &'static reqwest::Client {
    &SHARED_NO_PROXY
}

/// Pick the pooled client for a URL: loopback targets bypass any proxy.
pub fn client_for(url: &str) -> &'static reqwest::Client {
    if crate::agent::mcp_client::is_loopback_url(url) {
        &SHARED_NO_PROXY
    } else {
        &SHARED
    }
}
