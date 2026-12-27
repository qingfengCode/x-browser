import { describe, expect, it } from "vitest";
import { isLoopbackHost, isLoopbackHostname } from "./loopback";

describe("isLoopbackHost — URL inputs (WHATWG URL normalization)", () => {
  it.each([
    "http://127.0.0.1:11434/v1",
    "http://127.1/v1", // WHATWG normalizes 127.1 → 127.0.0.1
    "http://127.8.1.2/v1",
    "http://localhost:8080/v1",
    "http://LOCALHOST./v1",
    "http://sub.localhost/v1",
    "http://[::1]:8080/v1",
    "http://[0:0:0:0:0:0:0:1]:8080/v1",
    "http://[::ffff:127.0.0.1]:8080/",
    "http://[::ffff:7f00:1]:8080/",
    "http://[::FFFF:7F00:1]/",
    "http://evil.com@127.0.0.1:8080/v1", // userinfo before real loopback host
  ])("treats %s as loopback", (url) => {
    expect(isLoopbackHost(url)).toBe(true);
    expect(isLoopbackHostname(url)).toBe(true);
  });

  it.each([
    "http://127.0.0.1.evil.com/v1",
    "http://127.evil.com/v1",
    "http://127.0.0.1.nip.io.evil.com/v1",
    "http://evil-localhost/v1",
    "http://localhost.evil.com/v1",
    "http://evil-localhost.com/v1",
    "http://127.0.0.1@evil.com/v1", // userinfo trick — real host is evil.com
    "http://127.0.0.1.evil.com:8080/v1",
    "http://128.0.0.1/v1",
    "http://126.255.255.255/v1",
    "http://127.256.0.1/v1", // invalid IPv4 for WHATWG URL parser
    "http://[::]/v1",
    "http://[::ffff:128.0.0.1]/v1",
    "https://127.0.0.1.evil.com/v1",
    "not a url",
    "",
    "   ",
  ])("rejects non-loopback URL %s", (url) => {
    expect(isLoopbackHost(url)).toBe(false);
    expect(isLoopbackHostname(url)).toBe(false);
  });
});

describe("isLoopbackHost — bare host / IP / port inputs (backend is_loopback_host parity)", () => {
  it.each([
    "127.0.0.1",
    "127.0.0.1:11434",
    "127.8.1.2",
    "localhost",
    "LOCALHOST",
    "localhost.",
    "foo.localhost",
    "::1",
    "[::1]",
    "[::1]:16699",
    "0:0:0:0:0:0:0:1",
    "0:0:0:0::1",
    "::ffff:127.0.0.1",
    "[::ffff:127.0.0.1]",
    "[::ffff:7f00:1]",
    "  127.0.0.1  ",
  ])("accepts loopback host %s", (host) => {
    expect(isLoopbackHost(host)).toBe(true);
  });

  it.each([
    "127.0.0.1.evil.com",
    "127.evil.com",
    "127.0.0.1.nip.io.evil.com",
    "evil-localhost",
    "localhost.evil.com",
    "0.0.0.0",
    "192.168.1.20",
    "128.0.0.1",
    "127.255.256.0",
    "127.0.0.01", // leading zero rejected by strict Rust Ipv4Addr parity
    "127.1", // bare shorthand is not 4-octet IPv4 (only URLs normalize it)
    "127.0.0.1:evil",
    "fe80::1",
    "fe80::1%eth0",
    "::127.0.0.1", // IPv4-compatible (not IPv4-mapped ::ffff:)
    "::ffff:128.0.0.1",
    "::ffff:127.0.0.1.evil.com",
    "::1.evil.com",
    "[::1].evil.com",
    "[::1]evil.com",
    "[]",
    "",
  ])("rejects non-loopback host %s", (host) => {
    expect(isLoopbackHost(host)).toBe(false);
  });

  it("matches backend net.rs vectors for loopback_host edge cases", () => {
    // Mirrors the cases in src-tauri/src/net.rs tests.
    for (const u of [
      "http://127.0.0.1:11434/v1/chat/completions",
      "http://127.250.1.9/",
      "http://localhost:8080/v1",
      "http://LOCALHOST./v1",
      "http://sub.localhost/v1",
      "http://[::1]:3000/v1",
      "http://[::ffff:127.0.0.1]:8080/",
    ]) {
      expect(isLoopbackHost(u), u).toBe(true);
    }
    for (const u of [
      "https://example.com/",
      "http://128.0.0.1/",
      "http://126.255.255.255/",
      "http://127.0.0.1.example.com/",
      "http://localhost.example.com/",
    ]) {
      expect(isLoopbackHost(u), u).toBe(false);
    }
  });
});
