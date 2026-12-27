// Shared loopback host/URL predicate, aligned with the backend contract in
// `src-tauri/src/net.rs` (`is_loopback_host` / `is_loopback_url`):
// - `localhost` (case-insensitive, optional trailing dot) and `*.localhost`
// - strict 4-octet decimal IPv4 in 127.0.0.0/8 (no leading-zero octets)
// - IPv6 `::1` and IPv4-mapped IPv6 (`::ffff:127.0.0.1`, including WHATWG URL's
//   compressed hex form `::ffff:7f00:1`)
//
// `isLoopbackHost` accepts EITHER a full URL with scheme (its hostname is
// extracted via WHATWG `URL`, so shorthand like `http://127.1/v1` normalizes
// to `127.0.0.1`) OR a bare `host` / `host:port` / `::1` / `[::1]` /
// `[::1]:port` string. Lookalike domains such as `127.0.0.1.evil.com`,
// `127.evil.com` or `evil-localhost` NEVER match.

/** Rust `Ipv4Addr::from_str` semantics: exactly 4 decimal octets, 0..255,
 *  no leading zeros (avoids octal/abbreviated IPv4 ambiguity). */
function parseStrictIpv4(s: string): [number, number, number, number] | null {
  const parts = s.split(".");
  if (parts.length !== 4) return null;
  const out: number[] = [];
  for (const p of parts) {
    if (!/^\d{1,3}$/.test(p)) return null;
    if (p.length > 1 && p.startsWith("0")) return null;
    const n = Number(p);
    if (n > 255) return null;
    out.push(n);
  }
  return out as [number, number, number, number];
}

/** Parse an IPv6 literal (without brackets/zone id) into its eight 16-bit
 *  words, or return null when the syntax is invalid. */
function parseIpv6Words(h: string): number[] | null {
  if (!h || h.includes("%")) return null;
  const dc = h.indexOf("::");
  if (dc !== -1 && h.indexOf("::", dc + 2) !== -1) return null;

  const parseGroups = (part: string): number[] | null => {
    if (!part) return [];
    const segs = part.split(":");
    const out: number[] = [];
    for (let i = 0; i < segs.length; i++) {
      const seg = segs[i];
      if (seg.includes(".")) {
        // An embedded IPv4 quad is only valid as the final segment.
        if (i !== segs.length - 1) return null;
        const v4 = parseStrictIpv4(seg);
        if (!v4) return null;
        out.push((v4[0] << 8) | v4[1], (v4[2] << 8) | v4[3]);
      } else {
        if (!/^[0-9a-f]{1,4}$/.test(seg)) return null;
        out.push(parseInt(seg, 16));
      }
    }
    return out;
  };

  if (dc !== -1) {
    const left = parseGroups(h.slice(0, dc));
    const right = parseGroups(h.slice(dc + 2));
    if (!left || !right) return null;
    const missing = 8 - left.length - right.length;
    if (missing < 1) return null;
    const words = [...left, ...new Array<number>(missing).fill(0), ...right];
    return words.length === 8 ? words : null;
  }
  const all = parseGroups(h);
  return all && all.length === 8 ? all : null;
}

function isLoopbackIpv6Words(words: number[]): boolean {
  // `::1` (all zeroes except final word 1)
  let loop = true;
  for (let i = 0; i < 7; i++) {
    if (words[i] !== 0) {
      loop = false;
      break;
    }
  }
  if (loop && words[7] === 1) return true;
  // IPv4-mapped `::ffff:a.b.c.d` (words 0..4 zero, word 5 = 0xffff): check
  // that the embedded IPv4 address's first octet is 127 (127.0.0.0/8).
  if (
    words[0] === 0 &&
    words[1] === 0 &&
    words[2] === 0 &&
    words[3] === 0 &&
    words[4] === 0 &&
    words[5] === 0xffff
  ) {
    return ((words[6] >> 8) & 0xff) === 127;
  }
  return false;
}

function isLoopbackBareName(host: string): boolean {
  const h = host.toLowerCase().replace(/\.+$/, "");
  if (!h) return false;
  if (h === "localhost" || h.endsWith(".localhost")) return true;
  const v4 = parseStrictIpv4(h);
  return v4 ? v4[0] === 127 : false;
}

/** Validate an already-extracted host (no scheme, optional brackets/port). */
function isLoopbackExtractedHost(rawHost: string): boolean {
  const raw = (rawHost || "").trim();
  if (!raw) return false;

  if (raw.startsWith("[")) {
    const close = raw.indexOf("]");
    if (close === -1) return false;
    // Anything after `[...]` may ONLY be `:port` — never `.evil.com` etc.
    const rest = raw.slice(close + 1).trim();
    if (rest !== "" && !/^:\d+$/.test(rest)) return false;
    const inner = raw.slice(1, close).trim().toLowerCase();
    const words = parseIpv6Words(inner);
    return words ? isLoopbackIpv6Words(words) : false;
  }

  const firstColon = raw.indexOf(":");
  if (firstColon !== -1) {
    if (raw.indexOf(":", firstColon + 1) !== -1) {
      // Two or more colons with no `[...]` wrapper → bare IPv6 literal (no port).
      const words = parseIpv6Words(raw.toLowerCase());
      return words ? isLoopbackIpv6Words(words) : false;
    }
    // Single colon → `host:port`; require a numeric port so `127.0.0.1:evil`
    // or similar suffix tricks cannot ride on a valid prefix.
    const port = raw.slice(firstColon + 1).trim();
    if (!/^\d+$/.test(port)) return false;
    return isLoopbackBareName(raw.slice(0, firstColon));
  }

  return isLoopbackBareName(raw);
}

/**
 * True when `input` targets a loopback address. Accepts a full URL with
 * scheme (`http://127.1/v1`, `http://[::1]:8080/`) or a bare host/IP with
 * optional brackets/port (`127.0.0.1`, `127.0.0.1:11434`, `[::1]`, `localhost`).
 */
export function isLoopbackHost(input: string): boolean {
  const s = (input || "").trim();
  if (!s) return false;
  if (/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(s)) {
    try {
      const u = new URL(s);
      return isLoopbackExtractedHost(u.hostname);
    } catch {
      return false;
    }
  }
  return isLoopbackExtractedHost(s);
}

/** Alias for callers passing a `URL.hostname` or host-like string. */
export const isLoopbackHostname = isLoopbackHost;
