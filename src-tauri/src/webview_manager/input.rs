//! Address-bar input resolution: typed URLs vs search queries.

/// Whether `u` is one of the browser's OWN application origins (`tauri:` /
/// `asset:` / `ipc:` schemes or `tauri.localhost` / `asset.localhost` /
/// `ipc.localhost` hosts).
///
/// Tab webviews must NEVER load these as a document: `tauri.localhost` (and
/// `tauri://localhost`) serves the browser chrome itself, where wry injects
/// `__TAURI_INTERNALS__` and a valid IPC key. Subresource requests (e.g. an
/// `<img src="asset://...">` icon) do not fire `on_navigation`, so blocking
/// these schemes/hosts on document navigations does not break asset icons.
/// Ordinary `localhost` / `127.0.0.1` dev servers on other ports are NOT
/// matched — only the exact app-internal hosts.
pub(crate) fn is_app_local_url(u: &url::Url) -> bool {
    if matches!(u.scheme(), "tauri" | "asset" | "ipc") {
        return true;
    }
    let host = u
        .host_str()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    matches!(
        host.as_str(),
        "tauri.localhost" | "asset.localhost" | "ipc.localhost"
    )
}

/// [`is_app_local_url`] plus the configured dev-server origin (`build.devUrl`,
/// which also serves the privileged chrome UI under `tauri dev`).
pub(crate) fn is_app_local_url_for_app(app: &tauri::AppHandle, u: &url::Url) -> bool {
    if is_app_local_url(u) {
        return true;
    }
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    app.config()
        .build
        .dev_url
        .as_ref()
        .is_some_and(|dev| dev.origin() == u.origin())
}

/// Resolve a typed URL for navigation. Inputs with a scheme we can actually
/// navigate to (`http`/`https`/`about`/`file`) are used verbatim; bare terms
/// (no scheme/dot) and other schemes (mailto:, tel:, … — WebView2 has no
/// protocol handlers) fall back to a search query against the configured
/// search engine. `search_url` is a template containing `{}` or `%s` (or a
/// prefix to which the encoded query is appended); empty falls back to Bing.
pub fn resolve_input(input: &str, search_url: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        // about:blank loads cleanly in WebView2 (unlike about:newtab, which it
        // rewrites to an error page). The start-page overlay is keyed off the
        // tab's `is_newtab` flag, not this URL.
        return "about:blank".to_string();
    }
    let lower = trimmed.to_lowercase();
    // The bare loopback literal needs its brackets to be a URL.
    if trimmed.eq_ignore_ascii_case("::1") {
        return "http://[::1]".to_string();
    }
    // "example.com:8080" / "localhost:3000/path" — a host with a numeric port,
    // not a URI scheme (checked before scheme detection, which would otherwise
    // read "example.com" as the scheme). Split the port at the first '/'
    // after the colon: the old rfind-based check rejected any URL with a path
    // ("example.com:8080/x" became a search query).
    if let Some(host) = schemeless_host(trimmed) {
        return format!("{}://{}", scheme_for_host(host), trimmed);
    }
    if has_uri_scheme(trimmed) {
        if lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("about:")
            || lower.starts_with("file://")
        {
            return trimmed.to_string();
        }
        // Unhandled scheme (mailto:, tel:, windows paths like C:\foo, …) —
        // searching for it is more useful than a dead navigation.
        return search_query(trimmed, search_url);
    }
    // "localhost:port" or "example.com" looks like a host; otherwise search.
    if looks_like_host(trimmed) {
        let host = trimmed.split(['/', ':']).next().unwrap_or(trimmed);
        format!("{}://{}", scheme_for_host(host), trimmed)
    } else {
        search_query(trimmed, search_url)
    }
}

/// The host of a scheme-less input that is plainly a host, when it is one:
///
/// - `host:port[/…]` — "example.com:8080/x";
/// - a bracketed IPv6 literal, with or without a port — "[::1]:8080",
///   "[2001:db8::1]/x" (the brackets make it unambiguous, so no port is
///   needed).
///
/// A bracketed literal only counts when it really is an IPv6 address —
/// "[foo: bar]" is a query, not a host.
fn schemeless_host(trimmed: &str) -> Option<&str> {
    if let Some(after) = trimmed.strip_prefix('[') {
        let close = after.find(']')?;
        let literal = &after[..close];
        let parsed = url::Url::parse(&format!("http://{trimmed}")).ok()?;
        return matches!(parsed.host(), Some(url::Host::Ipv6(_))).then_some(literal);
    }
    let colon = trimmed.find(':')?;
    let (host, rest) = (&trimmed[..colon], &trimmed[colon + 1..]);
    let port = rest.split('/').next().unwrap_or(rest);
    let host_port = !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && !host.is_empty()
        && !host.contains(['/', ':'])
        && (host.contains('.') || host.eq_ignore_ascii_case("localhost"));
    host_port.then_some(host)
}

/// The scheme a scheme-less host is navigated with. Addresses on this
/// machine get `http://`: a local development server almost never has a
/// certificate, so `https://localhost:3000` was a certificate error page on
/// every first visit. Everything else keeps the `https://` default.
fn scheme_for_host(host: &str) -> &'static str {
    if is_loopback_host(host) {
        "http"
    } else {
        "https"
    }
}

/// `localhost` (and its subdomains, which resolve to the loopback interface
/// like the bare name) and the loopback addresses, the IPv4 block
/// `127.0.0.0/8` and `::1`, in any of their spellings ("127.1", "0177.0.0.1",
/// "0:0:0:0:0:0:0:1").
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    // An IPv6 literal is only a host inside brackets; anything else is tried
    // bare. What is not an address parses as a domain name, or not at all.
    for candidate in [format!("http://{host}"), format!("http://[{host}]")] {
        if let Ok(parsed) = url::Url::parse(&candidate) {
            match parsed.host() {
                Some(url::Host::Ipv4(address)) => return address.is_loopback(),
                Some(url::Host::Ipv6(address)) => return address.is_loopback(),
                _ => {}
            }
        }
    }
    false
}

/// RFC 3986 scheme check: `<alpha> <alnum|+|-.>* ':'`.
fn has_uri_scheme(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(colon) = bytes.iter().position(|&b| b == b':') else {
        return false;
    };
    if colon == 0 || colon > 32 {
        return false;
    }
    let (head, rest) = (&bytes[..colon], &bytes[colon + 1..]);
    head.first().is_some_and(|b| b.is_ascii_alphabetic())
        && head[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        && rest.first().is_some_and(|b| *b != b' ') // "foo: bar" is a query, not a URI
}

/// Whether a scheme-less term should navigate as a host. Uses URL parsing so
/// that things like `3.14` (an incomplete IPv4 that the parser would
/// normalize to `3.0.0.14`) or strings with invalid hostname characters fall
/// back to search instead of a dead navigation.
fn looks_like_host(trimmed: &str) -> bool {
    if !(trimmed.contains('.') || trimmed.to_lowercase().starts_with("localhost")) {
        return false;
    }
    let Ok(parsed) = url::Url::parse(&format!("https://{}", trimmed)) else {
        return false;
    };
    // The parser normalizes hosts (trailing dot, IPv4 shorthand, IDN) — only
    // navigate when the host round-trips unchanged, modulo case/trailing dot.
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_part = trimmed.split(['/', ':']).next().unwrap_or(trimmed);
    host_part
        .trim_end_matches('.')
        .eq_ignore_ascii_case(host.trim_end_matches('.'))
}

fn search_query(trimmed: &str, search_url: &str) -> String {
    let q = urlencoding::encode_query(trimmed);
    let tmpl = search_url.trim();
    let tmpl = if tmpl.is_empty() {
        "https://www.bing.com/search?q={}"
    } else {
        tmpl
    };
    if tmpl.contains("{}") {
        tmpl.replacen("{}", &q, 1)
    } else if tmpl.contains("%s") {
        tmpl.replacen("%s", &q, 1)
    } else {
        format!("{}{}", tmpl, q)
    }
}

/// Minimal inline percent-encoding for a search query (avoids pulling a crate
/// just for this). Encodes everything except unreserved characters.
mod urlencoding {
    pub fn encode_query(input: &str) -> String {
        let mut out = String::with_capacity(input.len() * 3);
        for &b in input.as_bytes() {
            let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
            if safe {
                out.push(b as char);
            } else {
                out.push('%');
                out.push_str(&format!("{:02X}", b));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::{is_app_local_url, resolve_input};

    #[test]
    fn app_local_origins_are_recognized_and_normal_web_urls_are_not() {
        for raw in [
            "tauri://localhost/",
            "tauri://localhost/index.html",
            "http://tauri.localhost/",
            "https://tauri.localhost/index.html",
            "http://TAURI.LOCALHOST/",
            "http://tauri.localhost.:1234/",
            "asset://localhost/C:/x.png",
            "http://asset.localhost/C:/x.png",
            "http://ipc.localhost/",
            "ipc://localhost/",
        ] {
            let u: url::Url = raw.parse().unwrap();
            assert!(is_app_local_url(&u), "{raw} must be app-local");
        }
        for raw in [
            "https://example.com/",
            "http://localhost:1612/",
            "http://localhost:3000/",
            "http://tauri.localhost.evil.com/",
            "http://evil-tauri.localhost/",
            "http://127.0.0.1:8080/",
            "about:blank",
            "file:///C:/Users/u/a.html",
        ] {
            let u: url::Url = raw.parse().unwrap();
            assert!(!is_app_local_url(&u), "{raw} must NOT be app-local");
        }
        // resolve_input itself stays a pure resolver (does NOT turn app-local
        // http URLs into a search query); callers reject via is_app_local_url*.
        let resolved = resolve_input("http://tauri.localhost/", "");
        assert_eq!(resolved, "http://tauri.localhost/");
        assert!(is_app_local_url(&resolved.parse().unwrap()));
    }

    #[test]
    fn host_port_with_path_navigates() {
        assert_eq!(
            resolve_input("example.com:8080/path", ""),
            "https://example.com:8080/path"
        );
        assert_eq!(
            resolve_input("localhost:3000/x?y=1", ""),
            "http://localhost:3000/x?y=1"
        );
    }

    #[test]
    fn addresses_on_this_machine_default_to_http() {
        // A local development server has no certificate: `https://` here was
        // a certificate error page on every first visit.
        for (input, want) in [
            ("localhost:3000", "http://localhost:3000"),
            ("LOCALHOST:3000", "http://LOCALHOST:3000"),
            ("localhost", "http://localhost"),
            ("localhost/docs", "http://localhost/docs"),
            ("app.localhost:5173", "http://app.localhost:5173"),
            ("127.0.0.1:8080", "http://127.0.0.1:8080"),
            ("127.0.0.1", "http://127.0.0.1"),
            ("127.1.2.3:8000/x", "http://127.1.2.3:8000/x"),
            ("::1", "http://[::1]"),
            ("[::1]", "http://[::1]"),
            ("[::1]:8080", "http://[::1]:8080"),
            ("[::1]:8080/x?y=1", "http://[::1]:8080/x?y=1"),
            ("[0:0:0:0:0:0:0:1]/", "http://[0:0:0:0:0:0:0:1]/"),
        ] {
            assert_eq!(resolve_input(input, ""), want, "input {input:?}");
        }
        // An explicit scheme always wins.
        assert_eq!(
            resolve_input("https://localhost:3000", ""),
            "https://localhost:3000"
        );
    }

    #[test]
    fn remote_hosts_keep_https_and_queries_stay_queries() {
        // Only loopback addresses are "this machine".
        for (input, want) in [
            ("example.com:8080", "https://example.com:8080"),
            ("example.com", "https://example.com"),
            ("localhost.evil.com:8080", "https://localhost.evil.com:8080"),
            ("127.0.0.1.nip.io:8080", "https://127.0.0.1.nip.io:8080"),
            // A bracketed IPv6 literal somewhere else navigates too (it used
            // to be sent to the search engine), with the default scheme.
            ("[2001:db8::1]:8080", "https://[2001:db8::1]:8080"),
            ("[2001:db8::1]/x", "https://[2001:db8::1]/x"),
        ] {
            assert_eq!(resolve_input(input, ""), want, "input {input:?}");
        }
        // Brackets alone do not make a host.
        for input in ["[foo: bar]", "[not-an-address]", "[x](y)", "localhost:abc"] {
            let got = resolve_input(input, "");
            assert!(
                got.contains("bing.com") || got.starts_with("https://www.bing"),
                "{input:?} → {got}"
            );
        }
    }

    #[test]
    fn real_urls_keep_their_scheme() {
        assert_eq!(
            resolve_input("https://example.com:8080/path", ""),
            "https://example.com:8080/path"
        );
        assert_eq!(
            resolve_input("http://example.com", ""),
            "http://example.com"
        );
    }

    #[test]
    fn non_urls_still_search() {
        let searched = resolve_input("hello world", "");
        assert!(searched.contains("hello"), "{searched}");
        assert!(!searched.starts_with("https://hello"), "{searched}");
        // A Windows path looks scheme-like but must not become a host.
        let path = resolve_input("C:\\foo\\bar", "");
        assert!(!path.starts_with("https://C"), "{path}");
    }
}
