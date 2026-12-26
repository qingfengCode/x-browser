import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import type { McpAuditEntry, McpServerSettings } from "../../lib/tauri";

const { getMcpAuditLog, clearMcpAuditLog } = vi.hoisted(() => ({
  getMcpAuditLog: vi.fn(),
  clearMcpAuditLog: vi.fn(),
}));

vi.mock("../../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../../lib/tauri")>();
  return {
    ...orig,
    getMcpAuditLog,
    clearMcpAuditLog,
  };
});

import AuditSection from "./AuditSection.vue";

function makeEntry(id: number, ok = true): McpAuditEntry {
  return {
    id,
    time: 1_700_000_000_000 + id,
    tool: ok ? "list_tabs" : "navigate",
    arguments: "{}",
    ok,
    error: ok ? null : "denied",
    durationMs: 3,
    client: "test-client 1.0",
  };
}

function initialSettings(over: Partial<McpServerSettings> = {}): McpServerSettings {
  return {
    enabled: false,
    host: "127.0.0.1",
    port: 16699,
    apiKey: "",
    ...over,
  } as McpServerSettings;
}

describe("AuditSection", () => {
  const wrappers: VueWrapper[] = [];
  let originalVisibility: PropertyDescriptor | undefined;

  function mountSection(
    props: { initial?: McpServerSettings; active?: boolean } = {},
  ): VueWrapper<InstanceType<typeof AuditSection>> {
    const w = mount(AuditSection, {
      props: {
        initial: props.initial ?? initialSettings(),
        active: props.active ?? true,
      },
      attachTo: document.body,
    });
    wrappers.push(w as unknown as VueWrapper);
    return w;
  }

  async function setMax(w: VueWrapper<InstanceType<typeof AuditSection>>, value: string) {
    const input = w.find<HTMLInputElement>('input[type="number"]');
    await input.setValue(value);
  }

  beforeEach(() => {
    getMcpAuditLog.mockReset().mockResolvedValue([]);
    clearMcpAuditLog.mockReset().mockResolvedValue(undefined);
    originalVisibility = Object.getOwnPropertyDescriptor(document, "visibilityState");
  });

  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
    vi.useRealTimers();
    if (originalVisibility) {
      Object.defineProperty(document, "visibilityState", originalVisibility);
    }
    document.body.innerHTML = "";
  });

  it("never silently rewrites 6000 or out-of-range input to 100 and blocks collect", async () => {
    const w = mountSection();

    await setMax(w, "6000");
    expect((w.find('input[type="number"]').element as HTMLInputElement).value).toBe("6000");
    expect(w.find('input[type="number"]').classes()).toContain("invalid");
    expect(w.find('input[type="number"]').attributes("aria-invalid")).toBe("true");
    expect(w.text()).toContain("不能超过 5000");
    expect(() => w.vm.collect()).toThrow(/5000/);
    // Input itself was not mutated to 100 or anything else.
    expect((w.find('input[type="number"]').element as HTMLInputElement).value).toBe("6000");

    await setMax(w, "5001");
    expect(() => w.vm.collect()).toThrow();
    expect((w.find('input[type="number"]').element as HTMLInputElement).value).toBe("5001");

    for (const bad of ["0", "-5"]) {
      await setMax(w, bad);
      expect(() => w.vm.collect()).toThrow(/1–5000/);
      expect((w.find('input[type="number"]').element as HTMLInputElement).value).toBe(bad);
    }

    await setMax(w, "12.5");
    expect(() => w.vm.collect()).toThrow(/整数/);

    await setMax(w, "");
    expect(() => w.vm.collect()).toThrow();
  });

  it("collect accepts boundary integers and strips strings via number conversion", async () => {
    const w = mountSection({
      initial: initialSettings({ auditLogPersist: true, auditLogMaxEntries: 5000 }),
    });
    await flushPromises();
    expect(w.vm.collect()).toEqual({ auditLogPersist: true, auditLogMaxEntries: 5000 });

    for (const good of ["1", "250", "5000"]) {
      await setMax(w, good);
      expect(w.find(".field-error").exists()).toBe(false);
      expect(w.vm.collect().auditLogMaxEntries).toBe(Number(good));
    }
  });

  it("requires explicit confirmation before clearing and refreshes list and counts", async () => {
    const first = [makeEntry(2, false), makeEntry(1, true)];
    getMcpAuditLog.mockResolvedValueOnce(first);
    clearMcpAuditLog.mockResolvedValue(undefined);
    const w = mountSection();
    await flushPromises();

    expect(w.findAll(".log-row").length).toBe(2);
    await w.find("button.log-clear").trigger("click");
    expect(clearMcpAuditLog).not.toHaveBeenCalled();
    expect(w.find('[role="dialog"]').exists()).toBe(true);

    // Cancel keeps records intact.
    await w.find(".modal-actions .ghost").trigger("click");
    expect(w.find('[role="dialog"]').exists()).toBe(false);
    expect(clearMcpAuditLog).not.toHaveBeenCalled();

    // Escape also cancels without clearing.
    await w.find("button.log-clear").trigger("click");
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    await flushPromises();
    expect(w.find('[role="dialog"]').exists()).toBe(false);
    expect(clearMcpAuditLog).not.toHaveBeenCalled();

    // Confirm clears on backend and reloads.
    const afterClear = [makeEntry(3, true)];
    getMcpAuditLog.mockResolvedValueOnce(afterClear);
    await w.find("button.log-clear").trigger("click");
    await w.find('[data-test="confirm-clear"]').trigger("click");
    await flushPromises();

    expect(clearMcpAuditLog).toHaveBeenCalledTimes(1);
    expect(w.find('[role="dialog"]').exists()).toBe(false);
    expect(w.findAll(".log-row").length).toBe(1);
    expect(w.find(".log-count").text()).toContain("1 条");
  });

  it("shows clear errors without deleting the displayed list", async () => {
    getMcpAuditLog.mockResolvedValue([makeEntry(1, true)]);
    clearMcpAuditLog.mockRejectedValueOnce(new Error("disk locked"));
    const w = mountSection();
    await flushPromises();

    await w.find("button.log-clear").trigger("click");
    await w.find('[data-test="confirm-clear"]').trigger("click");
    await flushPromises();

    expect(clearMcpAuditLog).toHaveBeenCalledTimes(1);
    expect(w.text()).toContain("disk locked");
    // Failed clear never refetches with an empty buffer; clicking 刷新 restores view.
    expect(getMcpAuditLog).toHaveBeenCalledTimes(1);
    await w.find("button.log-action").trigger("click");
    await flushPromises();
    expect(w.findAll(".log-row").length).toBe(1);
  });

  it("polls every 2s only while active and visible, and cleans up on unmount", async () => {
    vi.useFakeTimers();
    getMcpAuditLog
      .mockResolvedValueOnce([makeEntry(1, true)])
      .mockResolvedValue([makeEntry(2, false), makeEntry(1, true)]);
    const w = mountSection({ active: true });
    await flushPromises();
    expect(getMcpAuditLog).toHaveBeenCalledTimes(1);
    expect(w.findAll(".log-row").length).toBe(1);

    // 2s tick brings in new in-memory entries without manual refresh.
    await vi.advanceTimersByTimeAsync(2000);
    await flushPromises();
    expect(getMcpAuditLog).toHaveBeenCalledTimes(2);
    expect(w.findAll(".log-row").length).toBe(2);

    // Switching to another settings tab stops polling.
    await w.setProps({ active: false });
    await vi.advanceTimersByTimeAsync(6000);
    expect(getMcpAuditLog).toHaveBeenCalledTimes(2);

    // Back to active tab: immediate reload + polling resumes.
    await w.setProps({ active: true });
    await flushPromises();
    expect(getMcpAuditLog).toHaveBeenCalledTimes(3);

    // Hiding the window pauses polling; becoming visible resumes it.
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => "hidden",
    });
    document.dispatchEvent(new Event("visibilitychange"));
    await vi.advanceTimersByTimeAsync(6000);
    expect(getMcpAuditLog).toHaveBeenCalledTimes(3);

    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => "visible",
    });
    document.dispatchEvent(new Event("visibilitychange"));
    await flushPromises();
    expect(getMcpAuditLog).toHaveBeenCalledTimes(4);

    // Unmount clears the interval so no background timer survives.
    w.unmount();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(getMcpAuditLog).toHaveBeenCalledTimes(4);
  });
});
