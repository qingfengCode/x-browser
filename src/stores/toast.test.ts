import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { TOAST_MS, useToastStore } from "./toast";

describe("toast store", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    vi.useFakeTimers();
  });
  afterEach(() => {
    // Drop the pending auto-dismiss timer before the next test starts.
    useToastStore().dismiss();
    vi.useRealTimers();
  });

  it("show puts a notice up and auto-dismisses it after TOAST_MS", () => {
    const toast = useToastStore();
    toast.show("出错了");
    expect(toast.current).toMatchObject({ text: "出错了", kind: "error" });
    vi.advanceTimersByTime(TOAST_MS - 1);
    expect(toast.current).not.toBeNull();
    vi.advanceTimersByTime(1);
    expect(toast.current).toBeNull();
  });

  it("a new notice replaces the older one; the same text only restarts the clock", () => {
    const toast = useToastStore();
    toast.show("A");
    const first = toast.current!.id;
    vi.advanceTimersByTime(TOAST_MS / 2);
    toast.show("A");
    // Not re-created (that would flash it)…
    expect(toast.current!.id).toBe(first);
    // …and the original deadline passing does not take it down.
    vi.advanceTimersByTime(TOAST_MS / 2);
    expect(toast.current?.text).toBe("A");

    toast.show("B", "info");
    expect(toast.current).toMatchObject({ text: "B", kind: "info" });
    expect(toast.current!.id).not.toBe(first);
    // The replaced notice's timer must not dismiss the new one early.
    vi.advanceTimersByTime(TOAST_MS / 2 + 1);
    expect(toast.current?.text).toBe("B");
  });

  it("dismiss clears the notice and its timer", () => {
    const toast = useToastStore();
    toast.show("A");
    toast.dismiss();
    expect(toast.current).toBeNull();

    toast.show("B");
    vi.advanceTimersByTime(TOAST_MS - 1);
    expect(toast.current?.text).toBe("B");
  });

  it("error prefixes the label and maps the error like errorMessage", () => {
    const toast = useToastStore();
    toast.error("复制失败", new Error("HTTP 401 Unauthorized"));
    expect(toast.current?.text).toBe("复制失败：API Key 无效或未授权");
    toast.error("保存失败", "disk full");
    expect(toast.current?.text).toBe("保存失败：disk full");
  });
});
