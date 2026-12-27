import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import type { ProviderConfig } from "../../lib/tauri";

vi.mock("../../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../../lib/tauri")>();
  return { ...orig, testProvider: vi.fn() };
});

import ModelSection from "./ModelSection.vue";

const KEY_SENTINEL = "••••••";

function makeProvider(overrides: Partial<ProviderConfig> = {}): ProviderConfig {
  return {
    name: "Alpha",
    format: "openai",
    baseUrl: "https://api.old.com/v1",
    apiKey: KEY_SENTINEL,
    model: "model-a",
    maxRounds: 0,
    maxOutputTokens: 0,
    contextLength: 0,
    requestTimeout: 0,
    multimodal: true,
    thinking: "auto",
    ...overrides,
  };
}

function modalInput(wrapper: VueWrapper, labelPrefix: string) {
  const label = wrapper
    .findAll(".modal-card .grid label")
    .find((l) => l.text().trim().startsWith(labelPrefix));
  expect(label, `modal label ${labelPrefix}`).toBeTruthy();
  return label!.find("input");
}

async function openEdit(wrapper: VueWrapper) {
  const card = wrapper.findAll(".provider")[0];
  expect(card).toBeTruthy();
  const editBtn = card.findAll("button").find((b) => b.text() === "编辑");
  expect(editBtn).toBeTruthy();
  await editBtn!.trigger("click");
  await flushPromises();
  expect(wrapper.find(".modal-card").exists()).toBe(true);
}

describe("ModelSection R-003 baseUrl change with scrubbed key", () => {
  const wrappers: VueWrapper[] = [];

  beforeEach(() => {
    setActivePinia(createPinia());
  });

  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
  });

  function mountModel(providers: Record<string, ProviderConfig>) {
    const w = mount(ModelSection, {
      props: { initialProviders: providers, initialActive: Object.keys(providers)[0] ?? null },
    });
    wrappers.push(w);
    return w;
  }

  it("warns on baseUrl change with sentinel key and rejects confirm without clearing key", async () => {
    const wrapper = mountModel({ p1: makeProvider() });
    await flushPromises();

    await openEdit(wrapper);
    expect(wrapper.find(".key-mismatch-hint").exists()).toBe(false);

    await modalInput(wrapper, "Base URL").setValue("https://api.evil.example/v1");
    expect(wrapper.find(".key-mismatch-hint").exists()).toBe(true);
    expect(wrapper.find(".key-mismatch-hint").text()).toContain(
      "Base URL 已变更，请重新输入 API Key",
    );

    await wrapper.find(".modal-actions .primary").trigger("click");
    await flushPromises();

    // Modal stays open; neither old URL overwritten nor key silently cleared.
    expect(wrapper.find(".modal-card").exists()).toBe(true);
    expect(wrapper.find(".form-error").text()).toContain("Base URL 已变更，请重新输入 API Key");
    expect((wrapper.find('input[type="password"]').element as HTMLInputElement).value).toBe(
      KEY_SENTINEL,
    );
    const still = wrapper.vm.collect().providers.p1;
    expect(still.baseUrl).toBe("https://api.old.com/v1");
    expect(still.apiKey).toBe(KEY_SENTINEL);

    // User enters a fresh key -> warning clears and save proceeds.
    await wrapper.find('input[type="password"]').setValue("sk-fresh-key");
    expect(wrapper.find(".key-mismatch-hint").exists()).toBe(false);
    await wrapper.find(".modal-actions .primary").trigger("click");
    await flushPromises();

    expect(wrapper.find(".modal-card").exists()).toBe(false);
    expect(wrapper.vm.collect().providers.p1.baseUrl).toBe("https://api.evil.example/v1");
    expect(wrapper.vm.collect().providers.p1.apiKey).toBe("sk-fresh-key");
  });

  it("ignores trailing slash / whitespace-only baseUrl differences and non-sentinel keys", async () => {
    const wrapper = mountModel({ p1: makeProvider() });
    await flushPromises();

    await openEdit(wrapper);
    await modalInput(wrapper, "Base URL").setValue("  https://api.old.com/v1///  ");
    expect(wrapper.find(".key-mismatch-hint").exists()).toBe(false);
    await wrapper.find(".modal-actions .primary").trigger("click");
    await flushPromises();
    expect(wrapper.find(".modal-card").exists()).toBe(false);
    expect(wrapper.vm.collect().providers.p1.apiKey).toBe(KEY_SENTINEL);

    // A freshly typed key is not the sentinel -> changing baseUrl with it is fine.
    await openEdit(wrapper);
    await modalInput(wrapper, "Base URL").setValue("https://api.other.example/v1");
    await wrapper.find('input[type="password"]').setValue("sk-new-key");
    expect(wrapper.find(".key-mismatch-hint").exists()).toBe(false);
    await wrapper.find(".modal-actions .primary").trigger("click");
    await flushPromises();
    expect(wrapper.find(".modal-card").exists()).toBe(false);
    expect(wrapper.vm.collect().providers.p1.apiKey).toBe("sk-new-key");
  });

  it("treats full /chat/completions suffix, default port/case and fragment as same endpoint", async () => {
    const wrapper = mountModel({ p1: makeProvider() });
    await flushPromises();

    await openEdit(wrapper);
    await modalInput(wrapper, "Base URL").setValue(
      " HTTPS://API.OLD.COM:443/v1/chat/completions#ignored-fragment ",
    );
    expect(wrapper.find(".key-mismatch-hint").exists()).toBe(false);
    await wrapper.find(".modal-actions .primary").trigger("click");
    await flushPromises();
    expect(wrapper.find(".modal-card").exists()).toBe(false);
    expect(wrapper.vm.collect().providers.p1.apiKey).toBe(KEY_SENTINEL);

    // Different query string changes the actual request target -> must warn.
    await openEdit(wrapper);
    await modalInput(wrapper, "Base URL").setValue(
      "https://api.old.com/v1/chat/completions?api-version=2025-01-01",
    );
    expect(wrapper.find(".key-mismatch-hint").exists()).toBe(true);
  });
});

describe("ModelSection R-061 required field validation", () => {
  const wrappers: VueWrapper[] = [];

  beforeEach(() => {
    setActivePinia(createPinia());
  });

  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
  });

  it("collect() throws clear Chinese errors naming the provider for blank model or baseUrl", () => {
    const w1 = mount(ModelSection, {
      props: {
        initialProviders: { "my-id": makeProvider({ name: "我的模型", model: "   " }) },
        initialActive: "my-id",
      },
    });
    wrappers.push(w1);
    expect(() => w1.vm.collect()).toThrowError(/我的模型/);
    expect(() => w1.vm.collect()).toThrowError(/模型名称.*不能为空/);

    const w2 = mount(ModelSection, {
      props: {
        initialProviders: { p2: makeProvider({ name: "Base空", baseUrl: "   " }) },
        initialActive: "p2",
      },
    });
    wrappers.push(w2);
    expect(() => w2.vm.collect()).toThrowError(/Base空/);
    expect(() => w2.vm.collect()).toThrowError(/Base URL 不能为空/);
  });

  it("confirmProvider blocks blank model / baseUrl in add modal", async () => {
    const w = mount(ModelSection, { props: { initialProviders: {}, initialActive: null } });
    wrappers.push(w);

    const addBtn = w.findAll("button").find((b) => b.text() === "+ 添加模型");
    await addBtn!.trigger("click");
    await flushPromises();

    await modalInput(w, "模型").setValue("   ");
    await w.find(".modal-actions .primary").trigger("click");
    await flushPromises();
    expect(w.find(".modal-card").exists()).toBe(true);
    expect(w.find(".form-error").text()).toContain("模型名称不能为空");
    expect(Object.keys(w.vm.collect().providers)).toHaveLength(0);

    await modalInput(w, "模型").setValue("glm-test");
    await modalInput(w, "Base URL").setValue("   ");
    await w.find(".modal-actions .primary").trigger("click");
    await flushPromises();
    expect(w.find(".form-error").text()).toContain("Base URL 不能为空");
    expect(Object.keys(w.vm.collect().providers)).toHaveLength(0);
  });
});

describe("ModelSection R-004 non-loopback HTTP warning and explicit confirmation", () => {
  const wrappers: VueWrapper[] = [];

  beforeEach(() => {
    setActivePinia(createPinia());
  });

  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
  });

  function httpCheckbox(w: VueWrapper) {
    return w.find('input[data-test="allow-insecure-http"]');
  }

  it("shows persistent warning for non-loopback http and only saves after checkbox consent", async () => {
    const w = mount(ModelSection, {
      props: {
        initialProviders: {
          p1: makeProvider({ apiKey: "sk-secret", baseUrl: "https://api.old.com/v1" }),
        },
        initialActive: "p1",
      },
    });
    wrappers.push(w);
    await flushPromises();

    await openEdit(w);
    expect(w.find(".http-key-warning").exists()).toBe(false);
    expect(httpCheckbox(w).exists()).toBe(false);

    await modalInput(w, "Base URL").setValue("http://192.168.1.50:11434/v1");
    expect(w.find(".http-key-warning").exists()).toBe(true);
    expect(w.find(".http-key-warning").text()).toContain(
      "非本机 HTTP 会明文发送 API Key 与对话内容",
    );
    expect(httpCheckbox(w).exists()).toBe(true);
    expect((httpCheckbox(w).element as HTMLInputElement).checked).toBe(false);

    // Unchecked -> formError asks for consent, nothing written, modal stays open.
    await w.find(".modal-actions .primary").trigger("click");
    await flushPromises();
    expect(w.find(".modal-card").exists()).toBe(true);
    expect(w.find(".form-error").text()).toContain("勾选");
    expect(w.find(".form-error").text()).toContain("HTTP");
    expect(w.vm.collect().providers.p1.baseUrl).toBe("https://api.old.com/v1");

    // Checked -> configuration is allowed (compatibility kept).
    await httpCheckbox(w).setValue(true);
    await w.find(".modal-actions .primary").trigger("click");
    await flushPromises();
    expect(w.find(".modal-card").exists()).toBe(false);
    expect(w.vm.collect().providers.p1.baseUrl).toBe("http://192.168.1.50:11434/v1");
    expect(w.vm.collect().providers.p1.apiKey).toBe("sk-secret");

    // Reopening edit resets consent to false even though URL is still HTTP.
    await openEdit(w);
    expect(httpCheckbox(w).exists()).toBe(true);
    expect((httpCheckbox(w).element as HTMLInputElement).checked).toBe(false);

    // Leaving non-loopback HTTP resets/hides the checkbox; returning shows it unchecked.
    await httpCheckbox(w).setValue(true);
    await modalInput(w, "Base URL").setValue("https://api.old.com/v1");
    expect(httpCheckbox(w).exists()).toBe(false);
    await modalInput(w, "Base URL").setValue("http://192.168.1.60:11434/v1");
    expect(httpCheckbox(w).exists()).toBe(true);
    expect((httpCheckbox(w).element as HTMLInputElement).checked).toBe(false);
  });

  it("never shows warning or HTTP checkbox for loopback http or https base URLs", async () => {
    const w = mount(ModelSection, {
      props: {
        // Non-sentinel key so this test isolates R-004 from R-003.
        initialProviders: { p1: makeProvider({ apiKey: "sk-plain" }) },
        initialActive: "p1",
      },
    });
    wrappers.push(w);
    await flushPromises();

    for (const url of [
      "http://127.0.0.1:11434/v1",
      "http://127.1/v1",
      "http://127.8.1.2/v1",
      "http://localhost:8080/v1",
      "http://sub.localhost/v1",
      "http://LOCALHOST./v1",
      "http://[::1]:8080/v1",
      "http://[::ffff:127.0.0.1]:8080/v1",
      "https://api.openai.com/v1",
    ]) {
      await openEdit(w);
      await modalInput(w, "Base URL").setValue(url);
      expect(w.find(".http-key-warning").exists(), url).toBe(false);
      expect(httpCheckbox(w).exists(), url).toBe(false);
      await w.find(".modal-actions .primary").trigger("click");
      await flushPromises();
      expect(w.find(".modal-card").exists()).toBe(false);
      expect(w.vm.collect().providers.p1.baseUrl).toBe(url);
    }
  });

  it("treats loopback-lookalike domains as non-loopback HTTP (warning + consent required to save)", async () => {
    const w = mount(ModelSection, {
      props: {
        initialProviders: {
          p1: makeProvider({ apiKey: "sk-secret", baseUrl: "https://api.old.com/v1" }),
        },
        initialActive: "p1",
      },
    });
    wrappers.push(w);
    await flushPromises();
    await openEdit(w);

    for (const url of [
      "http://127.0.0.1.evil.com/v1",
      "http://127.evil.com/v1",
      "http://127.0.0.1.nip.io.evil.com/v1",
      "http://evil-localhost/v1",
      "http://localhost.evil.com/v1",
    ]) {
      // Reset via a clean HTTPS URL first so consent is unchecked for each case.
      await modalInput(w, "Base URL").setValue("https://api.old.com/v1");
      expect(w.find(".http-key-warning").exists()).toBe(false);

      await modalInput(w, "Base URL").setValue(url);
      expect(w.find(".http-key-warning").exists(), url).toBe(true);
      expect(httpCheckbox(w).exists(), url).toBe(true);
      expect((httpCheckbox(w).element as HTMLInputElement).checked, url).toBe(false);

      // Saving without explicit consent is blocked and does not touch saved config.
      const savedBefore = w.vm.collect().providers.p1.baseUrl;
      await w.find(".modal-actions .primary").trigger("click");
      await flushPromises();
      expect(w.find(".modal-card").exists(), url).toBe(true);
      expect(w.find(".form-error").text(), url).toContain("HTTP");
      expect(w.vm.collect().providers.p1.baseUrl).toBe(savedBefore);
      expect(w.vm.collect().providers.p1.baseUrl).not.toBe(url);

      // Checking consent allows saving this URL (still non-loopback HTTP).
      await httpCheckbox(w).setValue(true);
      await w.find(".modal-actions .primary").trigger("click");
      await flushPromises();
      expect(w.find(".modal-card").exists(), url).toBe(false);
      expect(w.vm.collect().providers.p1.baseUrl).toBe(url);

      // Reopen for the next URL (consent reset to unchecked on open).
      await openEdit(w);
      expect((httpCheckbox(w).element as HTMLInputElement).checked).toBe(false);
    }
  });
});
