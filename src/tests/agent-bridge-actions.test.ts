/**
 * M37 / M38 / L02 regression tests against the production agent_bridge.js
 * running in fresh jsdom documents (so idMap/lastSeen/slots never leak across
 * cases). Geometry uses explicit getBoundingClientRect stubs because jsdom
 * does not compute layout.
 */
import { describe, expect, it } from "vitest";
import bridgeSource from "../../src-tauri/src/injection/agent_bridge.js?raw";

interface ActionBridge {
  getState: () => {
    elements: Array<Record<string, unknown> & { id: string | number }>;
  };
  locateElement: (
    query: string,
    opts?: { by?: string; limit?: number },
  ) => {
    count: number;
    candidates: Array<Record<string, unknown> & { id: string | number; disabled?: boolean; actionable?: boolean }>;
  };
  click: (id: string | number) => { ok: boolean; error?: string };
  fill: (id: string | number, value: string) => {
    ok: boolean; valueMatched?: boolean; valueNow?: string; error?: string;
  };
  typeText: (id: string | number, value: string) => {
    ok: boolean; valueMatched?: boolean; valueNow?: string; error?: string;
  };
  selectOption: (id: string | number, value: string | null, label?: string | null) => {
    ok: boolean; selected?: string; selectedIndex?: number;
    selectedMatched?: boolean; valueMatched?: boolean; error?: string;
  };
  uploadFile: (id: string | number, name: string, b64: string, mime?: string) => {
    ok: boolean; name?: string; size?: number; count?: number; error?: string;
  };
  actionProbe: (kind: string, id: string | number | null, value: string) => Record<string, unknown>;
  drag: (fromId: string | number, toId: string | number) => {
    ok: boolean; path?: string; verified?: boolean; error?: string;
  };
  dismissOverlay: () => Promise<{
    dismissed: boolean; remaining: number; clicked: Array<{ label: string; ok: boolean }>;
  }>;
  focusElement: (id: string | number) => {
    ok: boolean; focused?: boolean; focusTarget?: boolean; error?: string;
  };
}

interface WinLike {
  eval(src: string): unknown;
  close(): void;
  document: Document;
  HTMLElement: new (...args: never[]) => HTMLElement;
  setTimeout: (fn: () => void, ms?: number) => number;
  clearTimeout: (id: number) => void;
  __xbr?: ActionBridge;
  [key: string]: unknown;
}

interface JsdomModule {
  JSDOM: new (html: string, options: Record<string, unknown>) => { window: WinLike };
  VirtualConsole: new () => unknown;
}

function rect(l: number, t: number, w = 80, h = 24) {
  return { left: l, top: t, right: l + w, bottom: t + h, width: w, height: h, x: l, y: t } as DOMRect;
}

async function freshBridge(
  html: string,
  beforeEval?: (win: WinLike) => void,
) {
  // @ts-expect-error — untyped jsdom package
  const { JSDOM, VirtualConsole } = (await import("jsdom")) as JsdomModule;
  const dom = new JSDOM(html, {
    runScripts: "outside-only",
    pretendToBeVisual: true,
    url: "https://actions.example/page",
    virtualConsole: new VirtualConsole(),
  });
  const win = dom.window;
  Object.defineProperty(win.document, "readyState", { configurable: true, get: () => "complete" });
  win.setInterval = (() => 0) as unknown as WinLike["setTimeout"];
  beforeEval?.(win);
  win.eval(bridgeSource);
  const b = win.__xbr;
  if (!b) throw new Error("bridge missing");
  return { win, b };
}

function selectorId(b: ActionBridge, selector: string): string {
  const res = b.locateElement(selector, { by: "selector", limit: 20 });
  const c = res.candidates[0];
  if (!c) throw new Error(`selector did not resolve: ${selector}`);
  return String(c.id);
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

describe("M37 element ids, iframe pageRectOf and frame visibility", () => {
  it("exact element identity beats 32px proximity for same-signature buttons", async () => {
    const { win, b } = await freshBridge(
      "<!doctype html><body><div id='row'></div></body>",
    );
    try {
      const row = win.document.getElementById("row") as HTMLDivElement;
      const a = win.document.createElement("button");
      const bEl = win.document.createElement("button");
      a.textContent = "购买";
      bEl.textContent = "购买";
      const layoutTop = (el: Element) =>
        10 + Array.prototype.indexOf.call(row.children, el) * 20; // 20px apart (< 32px)
      a.getBoundingClientRect = () => rect(10, layoutTop(a));
      bEl.getBoundingClientRect = () => rect(10, layoutTop(bEl));
      row.append(a, bEl);

      let aClicks = 0;
      let bClicks = 0;
      const bind = () => {
        a.onclick = () => { aClicks++; };
        bEl.onclick = () => { bClicks++; };
      };
      bind();

      const st1 = b.getState();
      const ids1 = st1.elements.map((e) => String(e.id));
      expect(ids1).toHaveLength(2);
      expect(ids1[0]).not.toBe(ids1[1]);

      // Identify which id belongs to A by clicking once.
      b.click(ids1[0]);
      const idA = aClicks === 1 ? ids1[0] : ids1[1];
      const idB = idA === ids1[0] ? ids1[1] : ids1[0];
      aClicks = 0;
      bClicks = 0;

      // Swap DOM order: A now occupies y=30, B now occupies y=10 (positions swapped too).
      row.append(bEl, a);
      expect(a.getBoundingClientRect().top).toBe(30);
      expect(bEl.getBoundingClientRect().top).toBe(10);
      b.getState();

      // Old idA must STILL target node A, never B now at A's old position.
      expect(b.click(idA).ok).toBe(true);
      expect(aClicks).toBe(1);
      expect(bClicks).toBe(0);
      expect(b.click(idB).ok).toBe(true);
      expect(bClicks).toBe(1);
      expect(aClicks).toBe(1);

      // Replace BOTH with brand-new DOM nodes (framework list re-render) at the
      // same positions within 32px: duplicate-sig position fallback is FORBIDDEN.
      const nextA = win.document.createElement("button");
      const nextB = win.document.createElement("button");
      nextA.textContent = "购买";
      nextB.textContent = "购买";
      nextA.getBoundingClientRect = () => rect(10, 10);
      nextB.getBoundingClientRect = () => rect(10, 30);
      let nextAClicks = 0;
      nextA.onclick = () => { nextAClicks++; };
      // Parent delegation by reference avoids stale closure over old nodes.
      row.addEventListener("click", (ev) => {
        if ((ev.target as Element) === nextA) nextAClicks++;
      });
      row.replaceChildren(nextA, nextB);
      const st3 = b.getState();
      const ids3 = st3.elements.map((e) => String(e.id));
      expect(ids3).toHaveLength(2);
      expect(ids3).not.toContain(idA);
      expect(ids3).not.toContain(idB);
      // Clicking the stale old id is rejected as not-found, never routed to a new row.
      expect(b.click(idA).ok).toBe(false);
      expect(nextAClicks).toBe(0);
    } finally {
      win.close();
    }
  });

  it("unique single node replacement within 32px may reuse id (stable uniqueness)", async () => {
    const { win, b } = await freshBridge("<!doctype html><body></body>");
    try {
      const one = win.document.createElement("button");
      one.textContent = "唯一保存按钮";
      one.getBoundingClientRect = () => rect(40, 50);
      win.document.body.appendChild(one);
      const id1 = String(b.getState().elements[0].id);
      const clone = win.document.createElement("button");
      clone.textContent = "唯一保存按钮";
      clone.getBoundingClientRect = () => rect(43, 55); // within 32px, same unique sig
      let cloneClicked = false;
      clone.onclick = () => { cloneClicked = true; };
      one.replaceWith(clone);
      const id2 = String(b.getState().elements[0].id);
      expect(id2).toBe(id1);
      expect(b.click(id2).ok).toBe(true);
      expect(cloneClicked).toBe(true);
    } finally {
      win.close();
    }
  });

  it("pageRectOf uses top viewport + top native scroll only (no inner scroll double-count) and frame opacity/visibility checks", async () => {
    const { win, b } = await freshBridge(
      "<!doctype html><body><div id='wrap'><iframe id='f' aria-label='frame'></iframe></div></body>",
      (w) => {
        Object.defineProperty(w, "scrollX", { configurable: true, get: () => 40 });
        Object.defineProperty(w, "scrollY", { configurable: true, get: () => 50 });
      },
    );
    try {
      const frame = win.document.getElementById("f") as HTMLIFrameElement;
      frame.getBoundingClientRect = () => rect(500, 400, 300, 300);
      Object.defineProperty(frame, "clientLeft", { configurable: true, value: 2 });
      Object.defineProperty(frame, "clientTop", { configurable: true, value: 3 });
      const doc = frame.contentDocument!;
      const innerWin = frame.contentWindow!;
      // Inner frame is scrolled 300px: inner rect.top=100 ALREADY reflects that.
      Object.defineProperty(innerWin, "scrollY", { configurable: true, value: 300 });
      Object.defineProperty(innerWin, "pageYOffset", { configurable: true, value: 300 });
      const btn = doc.createElement("button");
      btn.setAttribute("aria-label", "iframe-inner-btn");
      btn.textContent = "购买";
      btn.getBoundingClientRect = () => rect(30, 100, 60, 20);
      doc.body.appendChild(btn);

      const findItem = () =>
        b.getState().elements.find((e) => e.name === "iframe-inner-btn");
      const item = findItem();
      expect(item).toBeTruthy();
      // viewportRect = (500 + 2 + 30, 400 + 3 + 100) = (532, 503); page adds ONLY top scroll (40, 50).
      expect(item!.vx).toBe(532);
      expect(item!.vy).toBe(503);
      expect(item!.x).toBe(572);
      expect(item!.y).toBe(553);
      // Old buggy formula added inner scrollY 300 -> y was 853.

      // Frame visibility chain checks style (stubbed nonzero rect keeps geometry non-zero
      // on purpose, so a geometry-only check would wrongly pass).
      frame.style.opacity = "0";
      expect(findItem()).toBeUndefined();
      frame.style.opacity = "";
      frame.style.visibility = "hidden";
      expect(findItem()).toBeUndefined();
      frame.style.visibility = "";
      frame.style.display = "none";
      expect(findItem()).toBeUndefined();
      frame.style.display = "";
      expect(findItem()).toBeTruthy();

      // Ancestor of the iframe (not the iframe itself) with opacity:0.
      const wrap = win.document.getElementById("wrap") as HTMLDivElement;
      wrap.getBoundingClientRect = () => rect(490, 390, 320, 320);
      wrap.style.opacity = "0";
      expect(findItem()).toBeUndefined();
      wrap.style.opacity = "";
      expect(findItem()).toBeTruthy();
    } finally {
      win.close();
    }
  });
});

describe("M38 action false-success hardening and L02 focus", () => {
  it("fill/typeText whitelist text controls, reject checkbox/radio and unified disabled states; locateElement metadata", async () => {
    const { win, b } = await freshBridge(
      `<!doctype html><body>
        <input id="txt" type="text" aria-label="txt-in" />
        <input id="cb" type="checkbox" aria-label="cb-in" />
        <input id="radio" type="radio" aria-label="radio-in" />
        <input id="hid" type="hidden" value="secret-default" />
        <fieldset disabled><input id="fs-in" type="text" aria-label="fs-in-label" /><input id="fs-file" type="file" /></fieldset>
        <input id="aria-in" type="text" aria-disabled="true" aria-label="aria-in-label" />
        <button id="aria-btn" aria-disabled="true">禁用按钮</button>
      </body>`,
    );
    try {
      const doc = win.document;
      const allIds = ["txt", "cb", "radio", "hid", "fs-in", "fs-file", "aria-in", "aria-btn"];
      for (const id of allIds) {
        (doc.getElementById(id) as HTMLElement).getBoundingClientRect = () => rect(10, 10, 100, 24);
      }
      const cbC = b.locateElement("#cb", { by: "selector" }).candidates[0];
      expect(cbC.disabled).toBe(false);
      expect(cbC.actionable).toBe(true);
      const fsC = b.locateElement("#fs-in", { by: "selector" }).candidates[0];
      expect(fsC.disabled).toBe(true);
      expect(fsC.actionable).toBe(false);

      const cb = doc.getElementById("cb") as HTMLInputElement;
      const cbVal = cb.value;
      const cbId = selectorId(b, "#cb");
      const fCb = b.fill(cbId, "yes");
      expect(fCb.ok).toBe(false);
      expect(fCb.error).toContain("click");
      expect(cb.checked).toBe(false);
      expect(cb.value).toBe(cbVal);
      expect(b.typeText(cbId, "yes").ok).toBe(false);
      expect(cb.checked).toBe(false);

      const radio = doc.getElementById("radio") as HTMLInputElement;
      const tRadio = b.typeText(selectorId(b, "#radio"), "on");
      expect(tRadio.ok).toBe(false);
      expect(tRadio.error).toContain("click");
      expect(radio.checked).toBe(false);

      expect(b.fill(selectorId(b, "#hid"), "x").ok).toBe(false);
      expect((doc.getElementById("hid") as HTMLInputElement).value).toBe("secret-default");

      const fsId = selectorId(b, "#fs-in");
      expect(b.fill(fsId, "blocked").ok).toBe(false);
      expect(b.typeText(fsId, "blocked").error).toContain("disabled");
      expect(b.fill(selectorId(b, "#aria-in"), "x").error).toContain("disabled");
      const btnClick = b.click(selectorId(b, "#aria-btn"));
      expect(btnClick.ok).toBe(false);
      expect(btnClick.error).toContain("disabled");

      // uploadFile also rejects fieldset-disabled file input.
      expect(b.uploadFile(selectorId(b, "#fs-file"), "a.txt", "aGk=")).toEqual(
        expect.objectContaining({ ok: false }),
      );

      // Ordinary text input still fills and verifies.
      const txtId = selectorId(b, "#txt");
      const ok = b.fill(txtId, "hello");
      expect(ok).toEqual(expect.objectContaining({ ok: true, valueMatched: true }));
      expect((doc.getElementById("txt") as HTMLInputElement).value).toBe("hello");
    } finally {
      win.close();
    }
  });

  it("selectOption distinguishes null from empty string, rejects disabled option/optgroup and reads back rollback", async () => {
    const { win, b } = await freshBridge(
      `<!doctype html><body><select id="s" aria-label="main-select">
        <option value="">EmptyVal</option>
        <option value="b">Bee</option>
        <option value="d" disabled>DisOpt</option>
        <optgroup label="g" disabled><option value="ogv">OGVal</option></optgroup>
      </select><select id="sd" disabled aria-label="dis-select"><option value="1">One</option></select>`,
    );
    try {
      const sel = win.document.getElementById("s") as HTMLSelectElement;
      const sId = selectorId(b, "#s");
      const rEmpty = b.selectOption(sId, "", null);
      expect(rEmpty.ok).toBe(true);
      expect(rEmpty.selected).toBe("");
      expect(rEmpty.selectedIndex).toBe(0);
      expect(rEmpty.selectedMatched).toBe(true);
      expect(rEmpty.valueMatched).toBe(true);

      // Unsupplied value + no label is NOT value:"" — returns a clear refusal.
      const rNull = b.selectOption(sId, null, null);
      expect(rNull.ok).toBe(false);
      expect(rNull.error).toBeTruthy();

      const rDisOpt = b.selectOption(sId, "d", null);
      expect(rDisOpt.ok).toBe(false);
      expect(rDisOpt.selectedMatched).toBe(false);
      expect(rDisOpt.error).toContain("disabled");
      expect(sel.value).toBe("");

      const rOptgroup = b.selectOption(sId, "ogv", null);
      expect(rOptgroup.ok).toBe(false);
      expect(rOptgroup.error).toContain("disabled");
      expect(sel.value).toBe("");

      const rLabel = b.selectOption(sId, null, "Bee");
      expect(rLabel.ok).toBe(true);
      expect(rLabel.selected).toBe("b");
      expect(sel.value).toBe("b");

      const sds = b.selectOption(selectorId(b, "#sd"), "1", null);
      expect(sds.ok).toBe(false);
      expect(sds.error).toContain("disabled");

      // Synchronous rollback during change: reported selected/value must be read back.
      const syncSel = win.document.createElement("select");
      syncSel.setAttribute("aria-label", "sync-sel");
      for (const v of ["x", "y"]) {
        const o = win.document.createElement("option");
        o.value = v;
        o.textContent = v.toUpperCase();
        syncSel.appendChild(o);
      }
      syncSel.getBoundingClientRect = () => rect(10, 40);
      syncSel.addEventListener("change", () => { syncSel.value = "x"; });
      win.document.body.appendChild(syncSel);
      const found = b.getState().elements.find((e) => e.name === "sync-sel");
      const rRoll = b.selectOption(String(found!.id), "y", null);
      expect(rRoll.ok).toBe(false);
      expect(rRoll.selectedMatched).toBe(false);
      expect(rRoll.valueMatched).toBe(false);
      expect(rRoll.selected).toBe("x");
      expect(rRoll.selectedIndex).toBe(0);
      const probe = b.actionProbe("select", found!.id, "y");
      expect(probe.selected).toBe("x");
      expect(probe.selectedMatched).toBe(false);
      expect(probe.valueMatched).toBe(false);
    } finally {
      win.close();
    }
  });

  it("selectOption treats a re-rendered option list still carrying the requested value as a match", async () => {
    const { win, b } = await freshBridge(
      `<!doctype html><body><select id="r" aria-label="rerender-select">
        <option value="a">A</option><option value="b">B</option><option value="c">C</option>
      </select></body>`,
    );
    try {
      const sel = win.document.getElementById("r") as HTMLSelectElement;
      // A framework that rebuilds this select's OWN options on every change:
      // same values, brand-new DOM nodes.
      sel.addEventListener("change", () => {
        const keep = sel.value;
        sel.innerHTML =
          '<option value="a">A</option><option value="b">B</option><option value="c">C</option>';
        sel.value = keep;
      });
      const id = selectorId(b, "#r");
      const r = b.selectOption(id, "b", null);
      expect(sel.value).toBe("b");
      expect(r.ok).toBe(true);
      expect(r.selectedMatched).toBe(true);
      expect(r.selected).toBe("b");
      expect(b.actionProbe("select", id, "b").selectedMatched).toBe(true);

      // Rebuilding AND moving the selection to another value still fails.
      sel.addEventListener("change", () => { sel.value = "c"; });
      const moved = b.selectOption(id, "a", null);
      expect(moved.ok).toBe(false);
      expect(moved.selectedMatched).toBe(false);
      expect(moved.valueMatched).toBe(false);
      expect(moved.selected).toBe("c");
    } finally {
      win.close();
    }
  });

  it("contenteditable multiline fill and actionProbe detect async framework rollback via valueNow/valueMatched", async () => {
    const { win, b } = await freshBridge(
      `<!doctype html><body><div id="ce" contenteditable="true" aria-label="rich-editor">初始</div></body>`,
    );
    try {
      const ce = win.document.getElementById("ce") as HTMLDivElement;
      ce.getBoundingClientRect = () => rect(10, 10, 200, 60);
      const st = b.getState();
      const item = st.elements.find((e) => e.name === "rich-editor");
      expect(item).toBeTruthy();
      const id = String(item!.id);
      const text = "第一行\n第二行";
      const r = b.fill(id, text);
      expect(r.ok).toBe(true);
      expect(r.valueMatched).toBe(true);
      expect(r.valueNow).toBe(text);
      expect(ce.textContent).toBe(text);

      const p0 = b.actionProbe("fill", id, text);
      expect(p0.valueMatched).toBe(true);
      expect(p0.valueNow).toBe(text);

      ce.addEventListener("input", () => {
        win.setTimeout(() => { ce.textContent = "框架模型原值"; }, 15);
      }, { once: true });
      const r2 = b.fill(id, "尝试写入的新值");
      expect(r2.valueMatched).toBe(true);
      await sleep(40);
      const p1 = b.actionProbe("fill", id, "尝试写入的新值");
      expect(p1.valueMatched).toBe(false);
      expect(p1.valueNow).toBe("框架模型原值");

      ce.textContent = "";
      const t = b.typeText(id, "ab");
      expect(t.valueMatched).toBe(true);
      expect(ce.textContent).toBe("ab");
    } finally {
      win.close();
    }
  });

  it("typeText inserts at the caret: the read-back checks the value the insertion should produce", async () => {
    const { win, b } = await freshBridge(
      `<!doctype html><body>
        <input id="pre" value="hello">
        <input id="mask" value="">
      </body>`,
    );
    try {
      const pre = win.document.getElementById("pre") as HTMLInputElement;
      const preId = selectorId(b, "#pre");

      // Caret at the end of the existing text: the typed text is APPENDED.
      pre.focus();
      pre.setSelectionRange(5, 5);
      const t1 = b.typeText(preId, " world");
      expect(t1.ok).toBe(true);
      expect(pre.value).toBe("hello world");
      // Comparing the whole value with the typed text alone reported
      // `false` here, which the agent turned into a hard failure.
      expect(t1.valueMatched).toBe(true);
      expect(t1.valueNow).toBe("hello world");
      expect(b.actionProbe("type", preId, " world").valueMatched).toBe(true);

      // A non-collapsed selection is replaced by the typed text.
      pre.setSelectionRange(0, 5);
      const t2 = b.typeText(preId, "goodbye");
      expect(pre.value).toBe("goodbye world");
      expect(t2.valueMatched).toBe(true);

      // A page that filters keystrokes (a masked input): the value differs
      // from what was typed — reported, with the real value for the model.
      const mask = win.document.getElementById("mask") as HTMLInputElement;
      const maskId = selectorId(b, "#mask");
      mask.addEventListener("keydown", (ev) => {
        if (ev.key >= "0" && ev.key <= "9") ev.preventDefault();
      });
      const t3 = b.typeText(maskId, "a1b2");
      expect(t3.ok).toBe(true);
      expect(mask.value).toBe("ab");
      expect(t3.valueMatched).toBe(false);
      expect(t3.valueNow).toBe("ab");
      const probe = b.actionProbe("type", maskId, "a1b2");
      expect(probe.valueMatched).toBe(false);
      expect(probe.valueNow).toBe("ab");
    } finally {
      win.close();
    }
  });

  it("uploadFile rejects file swap on change as well as clear", async () => {
    const { win, b } = await freshBridge(
      `<!doctype html><body><input type="file" id="u" aria-label="uploader" /></body>`,
      (w) => {
        const store = new WeakMap<object, unknown[]>();
        const proto = (w as unknown as { HTMLInputElement: { prototype: object } }).HTMLInputElement.prototype;
        Object.defineProperty(proto, "files", {
          configurable: true,
          get(this: object) { return store.get(this) ?? []; },
          set(this: object, value: unknown) {
            store.set(this, Array.isArray(value) ? value : value ? Array.from(value as ArrayLike<unknown>) : []);
          },
        });
        w.DataTransfer = class {
          private list: unknown[] = [];
          items = { add: (f: unknown) => { this.list.push(f); } };
          get files() { return this.list; }
        };
      },
    );
    try {
      const input = win.document.getElementById("u") as HTMLInputElement;
      input.getBoundingClientRect = () => rect(10, 10);
      const id = String(b.getState().elements[0].id);

      // Swap on change to a DIFFERENT name/size object -> uploadFile must refuse.
      input.addEventListener("change", () => {
        input.files = [{ name: "other.txt", size: 999 }] as unknown as FileList;
      }, { once: true });
      const swapped = b.uploadFile(id, "good.txt", "aGVsbG8=", "text/plain");
      expect(swapped.ok).toBe(false);
      expect(swapped.error).toContain("replaced");

      input.addEventListener("change", () => {
        // keep whatever setter put in (a fresh File)
      }, { once: true });
      const ok = b.uploadFile(id, "good.txt", "aGVsbG8=", "text/plain");
      expect(ok.ok).toBe(true);
      expect(ok.name).toBe("good.txt");
      expect(ok.size).toBe(5);
    } finally {
      win.close();
    }
  });

  it("dismissOverlay requires real clickEl success and visible reduction", async () => {
    const timers: Array<{ run: () => void; ms: number }> = [];
    const { win, b } = await freshBridge(
      `<!doctype html><body><div id="ov" aria-modal="true" style="position:fixed;z-index:999"><button id="cb" aria-label="关闭">关闭</button></div></body>`,
      (w) => {
        w.setTimeout = ((run: () => void, ms?: number) => {
          timers.push({ run, ms: ms ?? 0 });
          return timers.length;
        }) as unknown as WinLike["setTimeout"];
      },
    );
    try {
      const ov = win.document.getElementById("ov") as HTMLElement;
      const cb = win.document.getElementById("cb") as HTMLButtonElement;
      ov.getBoundingClientRect = () => rect(10, 10, 800, 600);
      cb.getBoundingClientRect = () => rect(20, 20, 60, 20);
      const cover = win.document.createElement("div");
      win.document.body.appendChild(cover);
      // Overlay center hits overlay itself; close-button center is occluded by `cover`.
      (win.document as unknown as { elementFromPoint: (x: number, y: number) => Element }).elementFromPoint =
        (x: number, y: number) => (x >= 20 && x <= 80 && y >= 20 && y <= 40 ? cover : ov);
      let realClicks = 0;
      cb.addEventListener("click", () => { realClicks++; });

      const p = b.dismissOverlay();
      // Run the scheduled 600ms re-check deterministically.
      for (const t of timers.splice(0)) if (t.ms === 600) t.run();
      const r = await p;
      expect(realClicks).toBe(0);
      expect(r.dismissed).toBe(false);
      expect(r.remaining).toBe(1);
      expect(r.clicked).toEqual([expect.objectContaining({ ok: false })]);
    } finally {
      win.close();
    }
  });

  it("drag chooses exactly one path, does not double-execute or swallow errors, and reports verified flag", async () => {
    const { win, b } = await freshBridge(
      `<!doctype html><body><div id="src" tabindex="0" draggable="false" aria-label="drag-src">S</div><div id="dst" tabindex="0" aria-label="drag-dst">D</div></body>`,
    );
    try {
      const src = win.document.getElementById("src") as HTMLElement;
      const dst = win.document.getElementById("dst") as HTMLElement;
      src.getBoundingClientRect = () => rect(20, 20, 40, 40);
      dst.getBoundingClientRect = () => rect(200, 20, 40, 40);
      (win.document as unknown as { elementFromPoint: () => Element }).elementFromPoint = () => dst;

      let pointerDown = 0, mouseDown = 0, dragStart = 0, drop = 0, dragEnd = 0;
      src.addEventListener("pointerdown", () => { pointerDown++; });
      src.addEventListener("mousedown", () => { mouseDown++; });
      src.addEventListener("dragstart", () => { dragStart++; });
      src.addEventListener("dragend", () => { dragEnd++; });
      dst.addEventListener("drop", () => { drop++; });
      src.setAttribute("draggable", "false");
      const dragItems = b.getState().elements;
      const fromId = String(dragItems.find((e) => e.name === "drag-src")!.id);
      const toId = String(dragItems.find((e) => e.name === "drag-dst")!.id);

      // Pointer/mouse path ONLY for non-draggable element.
      const rp = b.drag(fromId, toId);
      expect(rp.ok).toBe(true);
      expect(rp.path).toBe("pointer");
      expect(pointerDown).toBe(1);
      expect(mouseDown).toBe(1);
      expect(dragStart).toBe(0);
      expect(drop).toBe(0);
      expect(typeof rp.verified).toBe("boolean");
      expect(rp.verified).toBe(false); // no DOM effect yet -> explicitly unverified
      const dp = b.actionProbe("drag", fromId, "");
      expect(dp).toHaveProperty("domChanged");
      expect(typeof dp.verified).toBe("boolean");

      // HTML5 DnD path ONLY when draggable=true — pointer path NOT also run.
      src.setAttribute("draggable", "true");
      const rh = b.drag(fromId, toId);
      expect(rh.ok).toBe(true);
      expect(rh.path).toBe("html5-dnd");
      expect(dragStart).toBe(1);
      expect(drop).toBe(1);
      expect(dragEnd).toBe(1);
      expect(pointerDown).toBe(1); // unchanged from pointer run above
      expect(mouseDown).toBe(1);

      // Mid-sequence exception after 1st HTML5 event: returns ok:false and does NOT run pointer fallback.
      const origDispatch = src.dispatchEvent.bind(src);
      let calls = 0;
      (src as unknown as { dispatchEvent: (e: Event) => boolean }).dispatchEvent = (ev: Event) => {
        calls++;
        if (calls === 2) throw new Error("listener-host-object-failure");
        return origDispatch(ev);
      };
      const re = b.drag(fromId, toId);
      expect(re.ok).toBe(false);
      expect(re.path).toBe("html5-dnd");
      expect(re.error).toContain("listener-host-object-failure");
      expect(pointerDown).toBe(1);
      (src as unknown as { dispatchEvent: typeof origDispatch }).dispatchEvent = origDispatch;

      // Pointer path exception is NOT swallowed into ok:true.
      src.setAttribute("draggable", "false");
      (src as unknown as { dispatchEvent: (e: Event) => boolean }).dispatchEvent = () => {
        throw new Error("pointer-dispatch-boom");
      };
      const rpe = b.drag(fromId, toId);
      expect(rpe.ok).toBe(false);
      expect(rpe.path).toBe("pointer");
      expect(rpe.error).toContain("pointer-dispatch-boom");
    } finally {
      win.close();
    }
  });

  it("drag inside an iframe hit-tests inner document with inner-local coordinates", async () => {
    const { win, b } = await freshBridge("<!doctype html><body><iframe id='fr'></iframe></body>");
    try {
      const frame = win.document.getElementById("fr") as HTMLIFrameElement;
      frame.getBoundingClientRect = () => rect(300, 200, 200, 200);
      Object.defineProperty(frame, "clientLeft", { configurable: true, value: 0 });
      Object.defineProperty(frame, "clientTop", { configurable: true, value: 0 });
      const doc = frame.contentDocument!;
      const from = doc.createElement("div");
      from.setAttribute("aria-label", "frame-from");
      from.getBoundingClientRect = () => rect(10, 20, 40, 20);
      const to = doc.createElement("div");
      to.setAttribute("aria-label", "frame-to");
      to.getBoundingClientRect = () => rect(100, 100, 40, 20);
      doc.body.append(from, to);
      for (const el of [from, to]) {
        // Non-indexed ACTIONABLE? div without tabindex isn't ACTIONABLE — add tabindex via selector ensureId.
        el.setAttribute("tabindex", "0");
      }

      const innerHits: Array<[number, number]> = [];
      (doc as unknown as { elementFromPoint: (x: number, y: number) => Element }).elementFromPoint =
        (x: number, y: number) => { innerHits.push([x, y]); return to; };
      (win.document as unknown as { elementFromPoint: (x: number, y: number) => Element }).elementFromPoint =
        () => frame; // outer hit returns iframe -> elementFromPointDeep descends into inner doc

      const moves: Array<[number, number]> = [];
      to.addEventListener("pointermove", (ev) => {
        const pe = ev as PointerEvent;
        moves.push([pe.clientX, pe.clientY]);
      });

      b.getState();
      const items = b.getState().elements;
      const fromId = String(items.find((e) => e.name === "frame-from")!.id);
      const toId = String(items.find((e) => e.name === "frame-to")!.id);
      const r = b.drag(fromId, toId);
      expect(r.ok).toBe(true);
      expect(r.path).toBe("pointer");
      expect(innerHits.length).toBeGreaterThan(0);
      // First i=1 step: top x = (330) + ((420-330)*0.2) = 348 -> inner x = 348-300 = 48;
      // top y = (230) + ((310-230)*0.2) = 246 -> inner y = 246-200 = 46.
      expect(innerHits[0][0]).toBeCloseTo(48, 5);
      expect(innerHits[0][1]).toBeCloseTo(46, 5);
      expect(moves[0][0]).toBeCloseTo(48, 5);
      expect(moves[0][1]).toBeCloseTo(46, 5);
    } finally {
      win.close();
    }
  });

  it("focusElement returns ok:false with reason when focus fails and ok:true focused on success", async () => {
    const { win, b } = await freshBridge(
      `<!doctype html><body><div id="plain">不可聚焦普通文本</div><input id="inp" type="text" /><fieldset disabled><input id="fin" /></fieldset></body>`,
    );
    try {
      for (const id of ["plain", "inp", "fin"]) {
        (win.document.getElementById(id) as HTMLElement).getBoundingClientRect = () => rect(10, 10);
      }
      const fail = b.focusElement(selectorId(b, "#plain"));
      expect(fail.ok).toBe(false);
      expect(fail.focused).toBe(false);
      expect(fail.error).toBeTruthy();

      const dis = b.focusElement(selectorId(b, "#fin"));
      expect(dis.ok).toBe(false);
      expect(dis.error).toContain("disabled");

      const ok = b.focusElement(selectorId(b, "#inp"));
      expect(ok.ok).toBe(true);
      expect(ok.focused).toBe(true);
      expect(ok.focusTarget).toBe(true);
    } finally {
      win.close();
    }
  });
});
