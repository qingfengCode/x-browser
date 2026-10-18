//! Address-bar input resolution: typed URLs vs search queries.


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
    // "example.com:8080" / "localhost:3000/path" — a host with a numeric port,
    // not a URI scheme (checked before scheme detection, which would otherwise
    // read "example.com" as the scheme). Split the port at the first '/'
    // after the colon: the old rfind-based check rejected any URL with a path
    // ("example.com:8080/x" became a search query).
    let host_port = match trimmed.find(':') {
        None => false,
        Some(colon) => {
            let (host, rest) = (&trimmed[..colon], &trimmed[colon + 1..]);
            let port = rest.split('/').next().unwrap_or(rest);
            !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && !host.is_empty()
                && !host.contains(['/', ':'])
                && (host.contains('.') || host.eq_ignore_ascii_case("localhost"))
        }
    };
    if host_port {
        return format!("https://{}", trimmed);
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
        format!("https://{}", trimmed)
    } else {
        search_query(trimmed, search_url)
    }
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
    host_part.trim_end_matches('.').eq_ignore_ascii_case(host.trim_end_matches('.'))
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
    use super::resolve_input;

    #[test]
    fn host_port_with_path_navigates() {
        assert_eq!(
            resolve_input("example.com:8080/path", ""),
            "https://example.com:8080/path"
        );
        assert_eq!(
            resolve_input("localhost:3000/x?y=1", ""),
            "https://localhost:3000/x?y=1"
        );
    }

    #[test]
    fn real_urls_keep_their_scheme() {
        assert_eq!(
            resolve_input("https://example.com:8080/path", ""),
            "https://example.com:8080/path"
        );
        assert_eq!(resolve_input("http://example.com", ""), "http://example.com");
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
