import { afterEach, describe, expect, it, vi } from "vitest";
import { defineComponent, ref, watch } from "vue";
import { mount, type VueWrapper } from "@vue/test-utils";
import { useDragResize } from "./useDragResize";

function pointerEv(
  type: string,
  init: { clientY?: number; buttons?: number; button?: number; pointerId?: number } = {}
): PointerEvent {
  return new PointerEvent(type, {
    bubbles: true,
    cancelable: true,
    clientY: init.clientY ?? 0,
    buttons: init.buttons ?? 0,
    button: init.button ?? 0,
    pointerId: init.pointerId ?? 1,
  });
}

function mouseEv(
  type: string,
  init: { clientY?: number; buttons?: number; button?: number } = {}
): MouseEvent {
  return new MouseEvent(type, {
    bubbles: true,
    cancelable: true,
    clientY: init.clientY ?? 0,
    buttons: init.buttons ?? 0,
    button: init.button ?? 0,
  });
}

describe("useDragResize", () => {
  let wrappers: VueWrapper[] = [];

  function setup(opts: { min?: number; max?: number } = {}) {
    let api!: ReturnType<typeof useDragResize>;
    const watchSpy = vi.fn();
    const Host = defineComponent({
      setup() {
        const target = ref<HTMLElement | null>(null);
        api = useDragResize(target, opts);
        watch(api.height, (...args) => watchSpy(...args));
        return { target };
      },
      template: `<div ref="target" style="height: 100px"></div>`,
    });
    const wrapper = mount(Host, { attachTo: document.body });
    wrappers.push(wrapper);
    const el = wrapper.find("div").element as HTMLElement;
    Object.defineProperty(el, "offsetHeight", { value: 100, configurable: true });
    const setPointerCapture = vi.fn();
    const releasePointerCapture = vi.fn();
    el.setPointerCapture = setPointerCapture;
    el.releasePointerCapture = releasePointerCapture;
    return {
      wrapper,
      el,
      getHeight: () => api.height.value,
      onDown: (e: MouseEvent | PointerEvent) => api.onDown(e),
      setPointerCapture,
      releasePointerCapture,
      watchSpy,
    };
  }

  afterEach(() => {
    for (const w of wrappers) w.unmount();
    wrappers = [];
    document.body.innerHTML = "";
  });

  it("captures the pointer and updates height on pointermove, clamped to min/max", () => {
    const s = setup({ min: 60, max: 300 });
    s.onDown(pointerEv("pointerdown", { clientY: 200, buttons: 1, pointerId: 7 }));
    expect(s.setPointerCapture).toHaveBeenCalledWith(7);

    // Non-bubbling event dispatched on the capture target also reaches us.
    s.el.dispatchEvent(
      new PointerEvent("pointermove", {
        bubbles: false,
        clientY: 140,
        buttons: 1,
        pointerId: 7,
      })
    );
    expect(s.getHeight()).toBe(160);

    window.dispatchEvent(pointerEv("pointermove", { clientY: -500, buttons: 1, pointerId: 7 }));
    expect(s.getHeight()).toBe(300);

    window.dispatchEvent(pointerEv("pointermove", { clientY: 900, buttons: 1, pointerId: 7 }));
    expect(s.getHeight()).toBe(60);

    window.dispatchEvent(pointerEv("pointerup", { clientY: 900, buttons: 0, pointerId: 7 }));
    expect(s.releasePointerCapture).toHaveBeenCalledWith(7);
    window.dispatchEvent(pointerEv("pointermove", { clientY: 300, buttons: 1, pointerId: 7 }));
    expect(s.getHeight()).toBe(60);
  });

  it("ends on a 0-button move when mouseup happened outside the window", () => {
    const s = setup();
    s.onDown(pointerEv("pointerdown", { clientY: 200, buttons: 1, pointerId: 2 }));
    window.dispatchEvent(pointerEv("pointermove", { clientY: 170, buttons: 1, pointerId: 2 }));
    expect(s.getHeight()).toBe(130);

    // Outside mouseup never reached us; a 0-buttons move must NOT resize and
    // must end all future drag callbacks.
    window.dispatchEvent(pointerEv("pointermove", { clientY: 100, buttons: 0, pointerId: 2 }));
    expect(s.getHeight()).toBe(130);
    s.watchSpy.mockClear();
    window.dispatchEvent(pointerEv("pointermove", { clientY: 50, buttons: 1, pointerId: 2 }));
    window.dispatchEvent(mouseEv("mousemove", { clientY: 40, buttons: 1 }));
    expect(s.getHeight()).toBe(130);
    expect(s.watchSpy).not.toHaveBeenCalled();
    expect(s.releasePointerCapture).toHaveBeenCalledWith(2);
  });

  it.each([
    ["window blur", (_pid: number) => window.dispatchEvent(new Event("blur"))],
    [
      "pointercancel",
      (pid: number) => window.dispatchEvent(pointerEv("pointercancel", { buttons: 0, pointerId: pid })),
    ],
    [
      "lostpointercapture",
      (pid: number) => window.dispatchEvent(pointerEv("lostpointercapture", { buttons: 1, pointerId: pid })),
    ],
  ])("stops immediately on %s and ignores later moves", (_label, fireEnd) => {
    const s = setup();
    s.onDown(pointerEv("pointerdown", { clientY: 200, buttons: 1, pointerId: 4 }));
    window.dispatchEvent(pointerEv("pointermove", { clientY: 180, buttons: 1, pointerId: 4 }));
    expect(s.getHeight()).toBe(120);

    fireEnd(4);
    s.watchSpy.mockClear();
    window.dispatchEvent(pointerEv("pointermove", { clientY: 90, buttons: 1, pointerId: 4 }));
    window.dispatchEvent(mouseEv("mousemove", { clientY: 80, buttons: 1 }));
    expect(s.getHeight()).toBe(120);
    expect(s.watchSpy).not.toHaveBeenCalled();
  });

  it("cleans up listeners and pointer capture on unmount", () => {
    const s = setup();
    s.onDown(pointerEv("pointerdown", { clientY: 200, buttons: 1, pointerId: 9 }));
    window.dispatchEvent(pointerEv("pointermove", { clientY: 180, buttons: 1, pointerId: 9 }));
    expect(s.getHeight()).toBe(120);

    s.wrapper.unmount();
    expect(s.releasePointerCapture).toHaveBeenCalledWith(9);
    window.dispatchEvent(pointerEv("pointermove", { clientY: 100, buttons: 1, pointerId: 9 }));
    window.dispatchEvent(mouseEv("mousemove", { clientY: 100, buttons: 1 }));
    expect(s.getHeight()).toBe(120);
    expect(s.watchSpy).not.toHaveBeenCalledWith(150, 120, expect.anything());
  });

  it("supports MouseEvent from @mousedown callers with mouse fallback listeners", () => {
    const s = setup();
    // Simulate a prior pointerdown so mousedown path also captures its pointer.
    window.dispatchEvent(pointerEv("pointerdown", { clientY: 200, buttons: 1, pointerId: 3 }));
    s.onDown(mouseEv("mousedown", { clientY: 200, buttons: 1, button: 0 }));
    expect(s.setPointerCapture).toHaveBeenCalledWith(3);

    window.dispatchEvent(mouseEv("mousemove", { clientY: 150, buttons: 1 }));
    expect(s.getHeight()).toBe(150);
    window.dispatchEvent(mouseEv("mouseup", { clientY: 150, buttons: 0 }));
    window.dispatchEvent(mouseEv("mousemove", { clientY: 220, buttons: 1 }));
    expect(s.getHeight()).toBe(150);
  });
});
