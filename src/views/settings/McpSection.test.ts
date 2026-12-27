import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import type { McpServerConfig } from "../../lib/tauri";

vi.mock("../../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../../lib/tauri")>();
  return { ...orig, testMcpServer: vi.fn() };
});

import McpSection from "./McpSection.vue";

function makeServers(
  overrides: Record<string, Partial<McpServerConfig>> = {},
): Record<string, McpServerConfig> {
  const base: Record<string, McpServerConfig> = {
    s1: { name: "web-search", url: "https://mcp.example.com/mcp", apiKey: "••••••" },
  };
  for (const [k, v] of Object.entries(overrides)) {
    base[k] = { ...(base[k] ?? { name: k, url: "https://mcp.example.com/mcp", apiKey: "" }), ...v };
  }
  return base;
}

describe("McpSection R-061 URL validation", () => {
  const wrappers: VueWrapper[] = [];

  beforeEach(() => {
    setActivePinia(createPinia());
  });

  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
  });

  function mountMcp(servers: Record<string, McpServerConfig>) {
    const w = mount(McpSection, { props: { initialServers: servers } });
    wrappers.push(w);
    return w;
  }

  it("rejects empty / whitespace-only URLs naming the server", () => {
    for (const bad of ["", "   "]) {
      const w = mountMcp({ "search-1": { name: "搜索服务", url: bad, apiKey: "" } });
      expect(() => w.vm.collect()).toThrowError(/搜索服务/);
      expect(() => w.vm.collect()).toThrowError(/URL 不能为空/);
    }
  });

  it("rejects malformed URLs and non-http(s) protocols", () => {
    for (const bad of [
      "not a url",
      "ftp://example.com/mcp",
      "ws://example.com/mcp",
      "/relative/path",
    ]) {
      const w = mountMcp({ s1: { name: "fetcher", url: bad, apiKey: "" } });
      expect(() => w.vm.collect()).toThrowError(/fetcher/);
      expect(() => w.vm.collect()).toThrowError(/http/);
    }
  });

  it("accepts valid http and https URLs and returns a deep copy", () => {
    const servers: Record<string, McpServerConfig> = {
      a: { name: "local", url: "http://127.0.0.1:3000/mcp", apiKey: "" },
      b: { name: "remote", url: "https://example.com/mcp", apiKey: "tok" },
    };
    const w = mountMcp(servers);
    const out = w.vm.collect();
    expect(out).toEqual(servers);
    expect(out).not.toBe(servers);
  });

  it("blocks a newly added blank draft server at collect() until URL is filled", async () => {
    const w = mountMcp({});
    const addBtn = w.findAll("button").find((b) => b.text().trim() === "+ 添加 MCP 服务器");
    await addBtn!.trigger("click");
    await flushPromises();

    expect(() => w.vm.collect()).toThrowError(/URL 不能为空/);

    const urlInput = w.find('input[placeholder="https://…/mcp"]');
    await urlInput.setValue("https://new-mcp.example.com/mcp");
    expect(() => w.vm.collect()).not.toThrow();
    expect(Object.values(w.vm.collect())[0].url).toBe("https://new-mcp.example.com/mcp");
  });
});

describe("McpSection R-003 URL change with scrubbed key", () => {
  const wrappers: VueWrapper[] = [];

  beforeEach(() => {
    setActivePinia(createPinia());
  });

  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
  });

  function mountMcp(servers: Record<string, McpServerConfig>) {
    const w = mount(McpSection, { props: { initialServers: servers } });
    wrappers.push(w);
    return w;
  }

  it("throws when an existing server URL changes while apiKey is still the sentinel", async () => {
    const w = mountMcp(makeServers());
    await w.find('input[placeholder="https://…/mcp"]').setValue("https://other.example.com/mcp");

    expect(() => w.vm.collect()).toThrowError(/URL 已变更/);
    expect(() => w.vm.collect()).toThrowError(/重新输入密钥/);
  });

  it("allows unchanged URL (modulo outer spaces), new key, or explicit clear", async () => {
    const w1 = mountMcp(makeServers());
    await w1.find('input[placeholder="https://…/mcp"]').setValue("  https://mcp.example.com/mcp  ");
    expect(() => w1.vm.collect()).not.toThrow();

    const w2 = mountMcp(makeServers());
    await w2.find('input[placeholder="https://…/mcp"]').setValue("https://other.example.com/mcp");
    await w2.find('input[type="password"]').setValue("sk-new-token");
    expect(w2.vm.collect().s1.url).toBe("https://other.example.com/mcp");
    expect(w2.vm.collect().s1.apiKey).toBe("sk-new-token");

    // Explicit "" clear is user intent (not sentinel reuse) — allowed through.
    const w3 = mountMcp(makeServers());
    await w3.find('input[placeholder="https://…/mcp"]').setValue("https://other.example.com/mcp");
    await w3.find('input[type="password"]').setValue("");
    expect(w3.vm.collect().s1.apiKey).toBe("");
  });

  it("matches backend canonical MCP URL rules: fragment/port/case ok, trailing slash rejected", async () => {
    const same = mountMcp(makeServers());
    await same
      .find('input[placeholder="https://…/mcp"]')
      .setValue(" HTTPS://MCP.EXAMPLE.COM:443/mcp#fragment ");
    expect(() => same.vm.collect()).not.toThrow();

    const slash = mountMcp(makeServers());
    await slash
      .find('input[placeholder="https://…/mcp"]')
      .setValue("https://mcp.example.com/mcp/");
    expect(() => slash.vm.collect()).toThrowError(/URL 已变更/);
  });

  it("does not apply the changed-URL sentinel rule to newly added ids", async () => {
    const w = mountMcp({});
    await w
      .findAll("button")
      .find((b) => b.text().trim() === "+ 添加 MCP 服务器")!
      .trigger("click");
    await flushPromises();

    await w
      .find('input[placeholder="https://…/mcp"]')
      .setValue("https://brand-new.example.com/mcp");
    await w.find('input[type="password"]').setValue("••••••");
    expect(() => w.vm.collect()).not.toThrow();
  });
});
