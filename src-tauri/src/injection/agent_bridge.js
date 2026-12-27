/*
 * x-browser agent bridge — injected into every tab webview (initialization_script).
 *
 * Two responsibilities:
 *   1. Passive observation: report title/url/loading to Rust via an
 *      `xbr-internal:` pseudo-navigation that Rust's on_navigation handler
 *      intercepts and cancels (cross-origin pages can't use __TAURI__ IPC).
 *   2. Active control: expose `window.__xbr.*` functions that Rust drives via
 *      `Webview::eval` / `eval_with_callback`. These are the primitives the AI
 *      agent loop uses: index elements, read a simplified page state, click,
 *      fill, scroll, and extract article text.
 *
 * Element identification strategy (browser-use inspired): assign every
 * actionable element a stable numeric id via a `data-xb-id` attribute, and
 * return a compact list of {id, tag, role, name, text, type} so the LLM can
 * refer to elements by id. Rust executes actions by id.
 */
(function () {
  if (window.__xbr && window.__xbr.__installed) return;
  // Windows WebView2 runs initialization scripts in EVERY frame (wry ignores
  // `for_main_frame_only` there). An iframe copy would fire its own meta
  // reports — each one navigating the iframe to xbr-internal:// and destroying
  // its real content right after load — and would build a second element-id
  // table that shadows the top frame's ids. The top-frame copy already reaches
  // same-origin frames through `frameOf`, so subframe copies exit.
  if (window !== window.top) return;

  // --- native snapshots -------------------------------------------------------
  // The bridge object is frozen against replacement, but the NATIVES it
  // depends on stay patchable by the page AFTER injection: a hostile page can
  // swap JSON.stringify (corrupt send()/previews), redefine the input value
  // setter (fill()/type() would run page-controlled code), or fake
  // getComputedStyle (visibility/overlay observations lie). Init scripts run
  // BEFORE page scripts, so capture the originals once and route every bridge
  // use through these snapshots.
  var NAT = {
    stringify: JSON.stringify,
    encodeURIComponent: window.encodeURIComponent || encodeURIComponent,
    Promise: window.Promise,
    then: window.Promise && window.Promise.prototype && window.Promise.prototype.then,
    resolve: window.Promise && window.Promise.resolve,
    getComputedStyle: window.getComputedStyle,
    Event: window.Event,
    KeyboardEvent: window.KeyboardEvent,
    MouseEvent: window.MouseEvent,
    PointerEvent: window.PointerEvent,
    DragEvent: window.DragEvent,
    DataTransfer: window.DataTransfer,
    File: window.File,
    Uint8Array: window.Uint8Array,
    MutationObserver: window.MutationObserver,
    atob: window.atob,
    defineProperty: Object.defineProperty,
    String: window.String,
    Number: window.Number,
    isFinite: Number.isFinite,
    round: Math.round,
    min: Math.min,
    max: Math.max,
    abs: Math.abs,
    arrayFrom: Array.from,
    arrayIsArray: Array.isArray,
    arrPush: Array.prototype.push,
    arrSplice: Array.prototype.splice,
    arrIndexOf: Array.prototype.indexOf,
    arrSlice: Array.prototype.slice,
    arrConcat: Array.prototype.concat,
    arrJoin: Array.prototype.join,
    arrReverse: Array.prototype.reverse,
    arrMap: Array.prototype.map,
    Map: window.Map,
    WeakMap: window.WeakMap,
    Set: window.Set,
    mapGet: window.Map && window.Map.prototype && window.Map.prototype.get,
    mapSet: window.Map && window.Map.prototype && window.Map.prototype.set,
    mapDelete: window.Map && window.Map.prototype && window.Map.prototype.delete,
    mapHas: window.Map && window.Map.prototype && window.Map.prototype.has,
    mapClear: window.Map && window.Map.prototype && window.Map.prototype.clear,
    mapForEach: window.Map && window.Map.prototype && window.Map.prototype.forEach,
    weakMapGet: window.WeakMap && window.WeakMap.prototype && window.WeakMap.prototype.get,
    weakMapSet: window.WeakMap && window.WeakMap.prototype && window.WeakMap.prototype.set,
    weakMapHas: window.WeakMap && window.WeakMap.prototype && window.WeakMap.prototype.has,
    weakMapDelete: window.WeakMap && window.WeakMap.prototype && window.WeakMap.prototype.delete,
    setAdd: window.Set && window.Set.prototype && window.Set.prototype.add,
    setHas: window.Set && window.Set.prototype && window.Set.prototype.has,
    setDelete: window.Set && window.Set.prototype && window.Set.prototype.delete,
    setClear: window.Set && window.Set.prototype && window.Set.prototype.clear,
    setForEach: window.Set && window.Set.prototype && window.Set.prototype.forEach,
    setTimeout: window.setTimeout,
    clearTimeout: window.clearTimeout,
    RegExp: window.RegExp,
    regExpExec: window.RegExp && window.RegExp.prototype && window.RegExp.prototype.exec,
    strReplace: window.String && window.String.prototype && window.String.prototype.replace,
    strSlice: window.String && window.String.prototype && window.String.prototype.slice,
    strCodePointAt: window.String && window.String.prototype && window.String.prototype.codePointAt,
    setAttribute: window.Element && window.Element.prototype && window.Element.prototype.setAttribute,
    removeAttribute: window.Element && window.Element.prototype && window.Element.prototype.removeAttribute,
    hasOwn: Object.prototype.hasOwnProperty,
    matches: window.Element && window.Element.prototype && window.Element.prototype.matches,
    closest: window.Element && window.Element.prototype && window.Element.prototype.closest,
    getAttribute: window.Element && window.Element.prototype && window.Element.prototype.getAttribute,
    hasAttribute: window.Element && window.Element.prototype && window.Element.prototype.hasAttribute,
    getBoundingClientRect: window.Element && window.Element.prototype && window.Element.prototype.getBoundingClientRect,
    elementFromPoint: window.Document && window.Document.prototype && window.Document.prototype.elementFromPoint,
    shadowElementFromPoint: window.ShadowRoot && window.ShadowRoot.prototype && window.ShadowRoot.prototype.elementFromPoint,
    create: Object.create,
    keys: Object.keys,
    Error: window.Error,
    freeze: Object.freeze,
  };
  // Snapshot text getters and tree helpers safely (jsdom / older engines may
  // not implement innerText — guarded so bridge init never throws).
  (function () {
    NAT.innerTextGet = null;
    NAT.textContentGet = null;
    NAT.getRootNode = window.Node && window.Node.prototype && window.Node.prototype.getRootNode;
    try {
      var id = window.HTMLElement && Object.getOwnPropertyDescriptor(window.HTMLElement.prototype, "innerText");
      if (id && typeof id.get === "function") NAT.innerTextGet = id.get;
    } catch (e) {}
    try {
      var td = window.Node && Object.getOwnPropertyDescriptor(window.Node.prototype, "textContent");
      if (td && typeof td.get === "function") NAT.textContentGet = td.get;
    } catch (e) {}
    NAT.mapSizeGet = null;
    NAT.inputTypeGet = null;
    try {
      var md = window.Map && window.Map.prototype
        ? Object.getOwnPropertyDescriptor(window.Map.prototype, "size") : null;
      if (md && typeof md.get === "function") NAT.mapSizeGet = md.get;
    } catch (e) {}
    try {
      var itd = window.HTMLInputElement && window.HTMLInputElement.prototype
        ? Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "type") : null;
      if (itd && typeof itd.get === "function") NAT.inputTypeGet = itd.get;
    } catch (e) {}
  })();
  // Invoke a snapshotted native function without touching `.call` or `.apply`
  // at call time: both Function.prototype properties can be replaced later by
  // page script, whereas a bound `call` keeps its own [[Call]] target.
  var nativeCall = Function.prototype.call.bind(Function.prototype.call);
  function nativeIsFinite(v) {
    return nativeCall(NAT.isFinite, undefined, v);
  }
  function strOf(v) {
    return nativeCall(NAT.String, undefined, v);
  }
  function numOf(v) {
    return nativeCall(NAT.Number, undefined, v);
  }
  // Null-prototype dictionary for external string keys (M35): a page setting
  // `Object.prototype.foo = ...` can neither inject keys into `for...in` nor
  // make `dict["constructor"]` read an inherited function.
  function newDict() {
    return nativeCall(NAT.create, undefined, null);
  }
  function ownKeys(obj) {
    return nativeCall(NAT.keys, undefined, obj);
  }
  function hasOwnKey(obj, key) {
    try { return nativeCall(NAT.hasOwn, obj, key); } catch (e) { return false; }
  }
  // Collection/timer helpers always go through init-time snapshots so page
  // scripts replacing Map/WeakMap/Set.prototype methods or window timers after
  // injection cannot redirect bridge lookups or suppress its bookkeeping.
  function mapGet(m, k) { return nativeCall(NAT.mapGet, m, k); }
  function mapSet(m, k, v) { return nativeCall(NAT.mapSet, m, k, v); }
  function mapDelete(m, k) { return nativeCall(NAT.mapDelete, m, k); }
  function mapHas(m, k) { return nativeCall(NAT.mapHas, m, k); }
  function mapClear(m) { return nativeCall(NAT.mapClear, m); }
  function mapForEach(m, fn) { return nativeCall(NAT.mapForEach, m, fn); }
  function mapSize(m) { return NAT.mapSizeGet ? nativeCall(NAT.mapSizeGet, m) : 0; }
  function weakGet(m, k) { return nativeCall(NAT.weakMapGet, m, k); }
  function weakSet(m, k, v) { return nativeCall(NAT.weakMapSet, m, k, v); }
  function weakDelete(m, k) { return nativeCall(NAT.weakMapDelete, m, k); }
  function setAdd(s, v) { return nativeCall(NAT.setAdd, s, v); }
  function setHas(s, v) { return nativeCall(NAT.setHas, s, v); }
  function setClear(s) { return nativeCall(NAT.setClear, s); }
  function setForEach(s, fn) { return nativeCall(NAT.setForEach, s, fn); }
  function later(fn, ms) { return nativeCall(NAT.setTimeout, window, fn, ms); }
  function clearLater(id) { if (id !== null && id !== undefined) nativeCall(NAT.clearTimeout, window, id); }
  function setAttrNative(el, name, value) {
    if (NAT.setAttribute) nativeCall(NAT.setAttribute, el, name, value);
    else el.setAttribute(name, value);
  }
  function removeAttrNative(el, name) {
    if (NAT.removeAttribute) nativeCall(NAT.removeAttribute, el, name);
    else el.removeAttribute(name);
  }
  function pushOf(arr, v) { nativeCall(NAT.arrPush, arr, v); }
  function getAttr(el, name) {
    try {
      if (!el) return null;
      if (NAT.getAttribute) return nativeCall(NAT.getAttribute, el, name);
      return typeof el.getAttribute === "function" ? el.getAttribute(name) : null;
    } catch (e) { return null; }
  }
  function nativeTextContent(el) {
    if (!el) return "";
    try {
      if (NAT.textContentGet) return nativeCall(NAT.textContentGet, el) || "";
    } catch (e) {}
    try { return el.textContent || ""; } catch (e) { return ""; }
  }
  // Gate label text: never reads page-replaceable `el.innerText` directly.
  // Uses snapshotted native innerText getter where the engine has one and
  // native Node.textContent otherwise (jsdom has no innerText getter).
  function gateInnerText(el) {
    if (!el) return "";
    if (NAT.innerTextGet) {
      try {
        var t = nativeCall(NAT.innerTextGet, el);
        if (t) return strOf(t);
      } catch (e) {}
    }
    return nativeTextContent(el);
  }
  function nativeRect(el) {
    try {
      if (NAT.getBoundingClientRect) return nativeCall(NAT.getBoundingClientRect, el);
    } catch (e) {}
    return el.getBoundingClientRect();
  }
  function composedContains(container, node) {
    if (!container || !node) return false;
    var cur = node;
    for (var i = 0; cur && i < 256; i++) {
      if (cur === container) return true;
      var next = null;
      try { next = cur.parentNode || null; } catch (e) { next = null; }
      if (!next) {
        var root = null;
        try {
          if (NAT.getRootNode && cur.nodeType) root = nativeCall(NAT.getRootNode, cur);
          else if (cur.nodeType && typeof cur.getRootNode === "function") root = cur.getRootNode();
        } catch (e) { root = null; }
        try { next = root && root.host ? root.host : null; } catch (e2) { next = null; }
      }
      if (!next || next === cur) break;
      cur = next;
    }
    return false;
  }
  function nativeMatches(el, selector) {
    if (!el) return false;
    try {
      if (NAT.matches) return nativeCall(NAT.matches, el, selector);
      if (typeof el.matches === "function") return el.matches(selector);
    } catch (e) {}
    return false;
  }
  // `closest` across open shadow boundaries via the composed tree (host chain).
  // Light-DOM ancestor hops are NOT depth-limited (deeply nested markup must
  // still reach its controlling button/link); only shadow-host transitions are
  // bounded as a loop guard.
  function composedClosest(el, selector) {
    var cur = el;
    var shadowHops = 0;
    while (cur) {
      if (nativeMatches(cur, selector)) return cur;
      var parent = null;
      try { parent = cur.parentElement || null; } catch (e) {}
      if (parent) { cur = parent; continue; }
      if (++shadowHops > 64) break;
      var root = null;
      try {
        if (NAT.getRootNode) root = nativeCall(NAT.getRootNode, cur);
        else if (typeof cur.getRootNode === "function") root = cur.getRootNode();
      } catch (e) { root = null; }
      var host = null;
      try { host = root && root.host ? root.host : null; } catch (e) { host = null; }
      cur = host;
    }
    return null;
  }
  // Snapshot the native `value` descriptors too: getOwnPropertyDescriptor at
  // CALL time returns whatever the page left on the prototype by then.
  var VALUE_DESCS = {};
  (function () {
    var protos = {
      input: window.HTMLInputElement,
      textarea: window.HTMLTextAreaElement,
      select: window.HTMLSelectElement,
    };
    var tags = ["input", "textarea", "select"];
    for (var i = 0; i < tags.length; i++) {
      var tag = tags[i];
      try {
        VALUE_DESCS[tag] = protos[tag] && protos[tag].prototype
          ? Object.getOwnPropertyDescriptor(protos[tag].prototype, "value")
          : null;
      } catch (e) {
        VALUE_DESCS[tag] = null;
      }
    }
  })();

  // Snapshot the native geometry getters: window.scrollX/scrollY are
  // [Replaceable] and devicePixelRatio's getter can be redefined by page
  // scripts, which let a hostile page desync the engine's real-click danger
  // gate (elementInfoAt uses pageXOffset) from to_screen's coordinate math.
  var NAT_METRICS = (function () {
    var out = { scrollX: null, scrollY: null, dpr: null };
    function getterOf(name, alias) {
      var d = null;
      try {
        if (typeof Window !== "undefined" && Window.prototype) {
          d = Object.getOwnPropertyDescriptor(Window.prototype, name);
          if (!d && alias) d = Object.getOwnPropertyDescriptor(Window.prototype, alias);
        }
        // WebKit/jsdom put these accessors on the window instance itself;
        // Chromium puts them on Window.prototype. Snapshot whichever getter
        // exists NOW so a later window.scrollX = ... or defineProperty cannot
        // substitute a data property or a fake getter.
        if (!d) d = Object.getOwnPropertyDescriptor(window, name);
        if (!d && alias) d = Object.getOwnPropertyDescriptor(window, alias);
        if (d && typeof d.get === "function") return d.get;
      } catch (e) {}
      return null;
    }
    out.scrollX = getterOf("scrollX", "pageXOffset");
    out.scrollY = getterOf("scrollY", "pageYOffset");
    out.dpr = getterOf("devicePixelRatio", null);
    return out;
  })();

  function rawWindowScroll() {
    var sx = 0;
    var sy = 0;
    try {
      if (NAT_METRICS.scrollX) sx = numOf(nativeCall(NAT_METRICS.scrollX, window)) || 0;
    } catch (e) {}
    try {
      if (NAT_METRICS.scrollY) sy = numOf(nativeCall(NAT_METRICS.scrollY, window)) || 0;
    } catch (e) {}
    if (!nativeIsFinite(sx)) sx = 0;
    if (!nativeIsFinite(sy)) sy = 0;
    return { sx: sx, sy: sy };
  }

  function viewportMetrics() {
    var scroll = rawWindowScroll();
    var dpr = 1;
    try {
      if (NAT_METRICS.dpr) dpr = numOf(nativeCall(NAT_METRICS.dpr, window));
    } catch (e) {}
    if (!(dpr > 0) || !nativeIsFinite(dpr)) dpr = 1;
    dpr = nativeCall(NAT.min, Math, dpr, 8);
    dpr = nativeCall(NAT.max, Math, dpr, 0.25);
    return {
      sx: nativeCall(NAT.round, Math, scroll.sx),
      sy: nativeCall(NAT.round, Math, scroll.sy),
      dpr: dpr,
    };
  }

  function viewportMetricsJson() {
    return nativeCall(NAT.stringify, JSON, viewportMetrics());
  }

  // Native JSON.stringify entry for outer engine wrappers and other Rust
  // callers that genuinely need JSON text. A function own property on the
  // frozen __xbr export, backed by the init-time snapshot.
  function bridgeJson(value) {
    return nativeCall(NAT.stringify, undefined, value);
  }

  function errText(e) {
    try {
      if (typeof e === "string") return e;
      if (e && typeof e.message === "string") return e.message;
      if (e && e.message !== undefined && e.message !== null) return strOf(e.message);
      if (e === null || e === undefined) return strOf(e);
      var text = nativeCall(NAT.stringify, undefined, e);
      if (typeof text === "string") return text;
      return strOf(e);
    } catch (err) {
      return "script error";
    }
  }

  var DATA_ATTR = "data-xb-id";
  // id → element map, rebuilt on every index(). Elements inside shadow roots
  // are reachable through this map even though document.querySelector can't see
  // them (a querySelector-only lookup would fail for shadow-DOM targets).
  // Constructed and accessed exclusively through init-time snapshots (R-008).
  var idMap = new NAT.Map();
  // Same-origin iframe bookkeeping: element → frame path ("" = top document,
  // "0" = first iframe, "0/2" = nested). Recorded during index() so getState()
  // and sigOf() can tell frames apart; actions reach frame elements through the
  // idMap just like shadow-DOM targets.
  var frameOf = new NAT.WeakMap();
  // Stable id bookkeeping: ids are REUSED across getState() calls when an
  // element's signature (tag+role+name+text+href+DOM path) and page position
  // match the previous round, so scrolling / re-rendering / lazy loads don't
  // reshuffle every id (which would make the model click the wrong element).
  var lastSeen = newDict(); // signature -> [{ id, px, py, used }]
  var idCounter = 0;
  // URL before the most recent non-target action (fill/select/scroll/type/…).
  var lastActionUrl = "";

  // Action-scoped DOM tracking is kept PER TARGET ELEMENT id (R-043): a second
  // click/drag on another element gets its own baseline state, DOM counters and
  // MutationObserver, and never disconnects or resets the first target's probe.
  // A 5s timer disconnects each observer after the probe window has elapsed.
  var actionBaselines = new NAT.Map(); // "id:<strId>" -> entry
  var actionBaselineOrder = [];
  var ACTION_BASELINE_CAP = 64;
  // keyProbe() takes no element id, so keyboard actions have one dedicated slot
  // that element-targeted baselines never touch.
  var keyProbeBaseline = null;

  function actionProbeKey(el, id) {
    var key = id != null && id !== "" ? strOf(id) : "";
    if (!key && el) {
      try { key = attrValue(el, DATA_ATTR) || ""; } catch (e) { key = ""; }
    }
    return key ? "id:" + key : "anon";
  }

  function stopEntryObserver(entry) {
    if (!entry) return;
    if (entry.timer !== null) {
      try { clearLater(entry.timer); } catch (e) {}
      entry.timer = null;
    }
    if (entry.obs) {
      try { entry.obs.disconnect(); } catch (e) {}
      entry.obs = null;
    }
  }

  function composedParentOf(node) {
    if (!node) return null;
    var next = null;
    try { next = node.parentNode || null; } catch (e) { next = null; }
    if (!next) {
      var root = null;
      try {
        if (NAT.getRootNode && node.nodeType) root = nativeCall(NAT.getRootNode, node);
        else if (node.nodeType && typeof node.getRootNode === "function") root = node.getRootNode();
      } catch (e2) { root = null; }
      try { next = root && root.host ? root.host : null; } catch (e3) { next = null; }
    }
    return next && next !== node ? next : null;
  }

  var OTHER_CONTROL_SEL = "button, a[href], input, select, textarea, summary, [role=button], [role=link]";

  function nodeIsOtherControlBranch(target, node) {
    var cur = node && node.nodeType === 3 ? composedParentOf(node) : node;
    for (var i = 0; cur && cur !== target && i < 64; i++) {
      // Reached a common ancestor of node and target (also contains target):
      // anything higher belongs equally to both, so stop attributing branch.
      if (composedContains(cur, target)) return false;
      if (nativeMatches(cur, OTHER_CONTROL_SEL)) return true;
      cur = composedParentOf(cur);
    }
    return false;
  }

  // Target-attributable DOM mutations for targetDomChanged:
  //  - target itself / target subtree: always yes;
  //  - strict ANCESTORS of target (body, html, wrapper #root): NO — appending a
  //    background toast to body or toggling body.class must not fake success;
  //  - disjoint shallow sibling branches (a sibling counter <span>, a sibling
  //    dropdown <ul> toggling class): yes, when the common ancestor is above the
  //    page body and at most 3 hops above target, and the mutated branch is not
  //    another interactive control's subtree (cross-target isolation, R-043).
  function nodeTouchesTarget(target, node) {
    if (!target || !node) return false;
    if (composedContains(target, node)) return true;
    if (composedContains(node, target)) return false;
    if (nodeIsOtherControlBranch(target, node)) return false;
    var anc = composedParentOf(target);
    for (var depth = 0; depth < 3 && anc; depth++) {
      if (anc === document.body || anc === document.documentElement) return false;
      if (composedContains(anc, node)) return true;
      anc = composedParentOf(anc);
    }
    return false;
  }

  function startEntryObserver(entry) {
    if (typeof NAT.MutationObserver !== "function" || !document.documentElement) {
      entry.fallbackDom = true;
      entry.tracked = !!changeObs;
      return;
    }
    var obs = null;
    try {
      obs = new NAT.MutationObserver(function (mutations) {
        var changed = false;
        var relatedBatch = false;
        for (var i = 0; i < mutations.length; i++) {
          var m = mutations[i];
          if (isEngineNode(m.target)) continue;
          var mChanged = false;
          var mRelated = false;
          if (m.type === "attributes") {
            if (m.attributeName === DATA_ATTR) continue;
            // Lazy-loaded image URLs changing on scroll aren't click effects.
            if (m.attributeName === "src" || m.attributeName === "srcset") continue;
            if (m.attributeName === "style") {
              if (setHas(hlElements, m.target)) continue;
              var clearedStyle = weakGet(hlClearedStyles, m.target);
              if (clearedStyle !== undefined) {
                if ((attrValue(m.target, "style") || "") === clearedStyle) continue;
                weakDelete(hlClearedStyles, m.target);
              }
            }
            if (m.oldValue !== null && m.oldValue === attrValue(m.target, m.attributeName)) continue;
            mChanged = true;
            mRelated = nodeTouchesTarget(entry.el, m.target);
          } else if (m.type === "characterData") {
            // Text edits inside target (or its shallow sibling status counter)
            // count; unrelated clocks / another control's label stay ignored
            // even for window-level domChanged (keeps cross-target isolation).
            var tnode = m.target.parentElement || m.target;
            if (entry.el && tnode) {
              mRelated = nodeTouchesTarget(entry.el, tnode);
              mChanged = mRelated;
            }
          } else if (m.type === "childList") {
            var real = false;
            if (m.addedNodes) {
              for (var k = 0; k < m.addedNodes.length; k++) {
                var an = m.addedNodes[k];
                if (isEngineNode(an)) continue;
                real = true;
                if (an && an.nodeType === 1) observeShadowRoots(an, obs);
              }
            }
            if (m.removedNodes) {
              for (var k2 = 0; k2 < m.removedNodes.length; k2++) {
                if (!isEngineNode(m.removedNodes[k2])) { real = true; break; }
              }
            }
            if (real) {
              mChanged = true;
              mRelated = nodeTouchesTarget(entry.el, m.target);
            }
          }
          if (mChanged) {
            changed = true;
            if (mRelated) relatedBatch = true;
          }
        }
        if (changed) {
          entry.mutations++;
          if (relatedBatch) entry.targetMutations++;
        }
      });
      obs.observe(document.documentElement, CHANGE_OBS_OPTS);
      observeShadowRoots(document.documentElement, obs);
      entry.obs = obs;
      entry.tracked = true;
      var tid = later(function () {
        if (entry.timer !== tid) return;
        entry.timer = null;
        try { obs.disconnect(); } catch (e) {}
        if (entry.obs === obs) entry.obs = null;
      }, 5000);
      entry.timer = tid;
    } catch (e) {
      if (obs) {
        try { obs.disconnect(); } catch (e2) {}
      }
      entry.obs = null;
      entry.timer = null;
      entry.fallbackDom = true;
      entry.tracked = !!changeObs;
    }
  }

  function newProbeBaseline(el) {
    var entry = {
      el: el || null,
      url: location.href,
      dom: domVersion,
      state: null,
      mutations: 0,
      targetMutations: 0,
      tracked: false,
      fallbackDom: false,
      obs: null,
      timer: null,
      dragRect: null,
    };
    startEntryObserver(entry);
    return entry;
  }

  function storeActionBaseline(key, entry) {
    var previous = mapGet(actionBaselines, key);
    if (previous) stopEntryObserver(previous);
    for (var i = 0; i < actionBaselineOrder.length; i++) {
      if (actionBaselineOrder[i] === key) {
        nativeCall(NAT.arrSplice, actionBaselineOrder, i, 1);
        break;
      }
    }
    pushOf(actionBaselineOrder, key);
    mapSet(actionBaselines, key, entry);
    while (actionBaselineOrder.length > ACTION_BASELINE_CAP) {
      var removed = nativeCall(NAT.arrSplice, actionBaselineOrder, 0, 1)[0];
      var old = mapGet(actionBaselines, removed);
      if (old) {
        stopEntryObserver(old);
        mapDelete(actionBaselines, removed);
      }
    }
  }

  // Snapshot the state right before an action so clickProbe can compare.
  function captureActionBaseline(el, id) {
    var key = actionProbeKey(el, id);
    var entry = newProbeBaseline(el);
    entry.state = {
      checked: el && el.checked !== undefined ? el.checked : undefined,
      selectedIndex: el && el.selectedIndex !== undefined ? el.selectedIndex : undefined,
      value: el && "value" in el ? el.value : undefined,
      open: el && el.open !== undefined ? el.open : undefined,
      expanded: el ? attrValue(el, "aria-expanded") : null,
    };
    storeActionBaseline(key, entry);
    lastActionUrl = entry.url;
    return entry;
  }
  // Upper bound on the element list sent to the model per turn (keeps prompts
  // bounded on huge pages; the cap prefers viewport-visible elements).
  var MAX_ELEMENTS = 120;
  // Selectors for "actionable" elements the agent may interact with.
  var ACTIONABLE =
    'a, button, input, textarea, select, summary, [role="button"], [role="link"], ' +
    '[role="checkbox"], [role="tab"], [role="menuitem"], [role="option"], ' +
    '[contenteditable="true"], [tabindex]';

  // --- passive reporting ----------------------------------------------------

  function label() {
    return window.__xbrLabel || "unknown";
  }

  function send(kind, payload, allowEarly) {
    try {
      // Never navigate before the document's `load` event has fired. The
      // pseudo-navigation below is cancelled by the host (on_navigation),
      // but the attempt alone makes Chromium DROP the document's pending
      // load event — pages that bootstrap from window load (e.g.
      // xiaoyouxi.qq.com, whose real app scripts are injected by an
      // onloadScript loader) would stay a hollow SSR shell forever. Early
      // reports are dropped, not queued: title/url/loading are all
      // re-reported from the load handler below.
      // `allowEarly` is the one deliberate exception — the stuck-document
      // fallbacks (see `reportMeta` / `scheduleEarlyMetaReport`).
      if (document.readyState !== "complete" && !allowEarly) return false;
      var data = nativeCall(NAT.encodeURIComponent, undefined, nativeCall(NAT.stringify, undefined, payload));
      var encLabel = nativeCall(NAT.encodeURIComponent, undefined, label());
      var url =
        "xbr-internal://" + kind + "?l=" + encLabel + "&d=" + data;
      window.location.href = url;
      return true;
    } catch (e) {
      /* best-effort */
      return false;
    }
  }

  // Whether a meta report got through while the document was `complete`.
  // Until then the pagehide hook (install section) still owes the engine one
  // report, which is what puts a stuck page into history.
  var loadReported = false;
  // Whether the early fallback report already went out for this document.
  // The damage the pre-load guard protects from is done at that point, so
  // later title changes need not be held back until a `load` that may never
  // come.
  var earlyMetaSent = false;
  // Ordered SPA history operations accumulated until a meta report actually
  // leaves the page (send() returns false while the document is still loading).
  var pendingMetaOps = [];
  var pendingMetaEventAt = 0;

  // One-time tickets for the browser shortcuts reported from the page (see
  // the shortcut section at the end of this script). Rust hands them over
  // through `armShortcuts`, and honours a report only while its ticket is
  // still unspent: a page can send this pseudo-navigation itself, so without
  // the ticket any script could claim the user pressed Ctrl+W.
  var shortcutTickets = [];
  // The next unspent ticket. An INDEX rather than `shift()` on purpose: the
  // page can patch `Array.prototype` after this script runs, and a patched
  // `shift`/`map` would hand it every ticket the browser issued — which is
  // the one thing this mechanism must not do. Own elements and `.length` are
  // not reachable through the prototype.
  var shortcutAt = 0;
  // Document activation sequence issued by Rust. Stays in this closure (not
  // on `window`) and changes only when Rust hands it a sequence value.
  var docSeq = 0;

  // Refill threshold: ask for the next batch while a few are still left, so
  // a refill that is dropped (before `load`) is simply asked for again.
  var SHORTCUT_REFILL_AT = 4;
  // Coalesced deferred ticket refill (M26): a keydown spends a ticket and then
  // asks for more. Sending both `key` and `arm` synchronously performs two
  // `location.href` writes in ONE JS task — the browser supersedes the first
  // uncommitted navigation with the second, dropping the key report. Defer the
  // `arm` report to its own task and coalesce bursts into a single timer.
  var armRefillTimer = null;
  function scheduleArmRefill() {
    if (armRefillTimer !== null) return;
    try {
      armRefillTimer = setTimeout(function () {
        armRefillTimer = null;
        send("arm", {});
      }, 0);
    } catch (e) {
      armRefillTimer = null;
    }
  }

  function setTicketBatch(tickets) {
    // Only tickets Rust issued are ever honoured — a page calling this with a
    // list of its own merely locks the page out of its shortcuts. No builtin
    // is invoked on the array (see `shortcutAt`).
    shortcutTickets = tickets || [];
    shortcutAt = 0;
  }

  function armShortcuts(tickets) {
    // TICKETS ONLY. Deliberately ignores any second argument: an old document
    // asking for more tickets during a navigation must NEVER pick up the new
    // navigation's docSeq and start passing Rust's equality check.
    setTicketBatch(tickets);
  }

  function armDocument(seq, tickets) {
    // Dedicated sequence+tickets channel for ContentLoading, BFCache fresh
    // restore and explicit initial/recovery realignment by Rust.
    setTicketBatch(tickets);
    if (
      typeof seq === "number" &&
      seq % 1 === 0 &&
      seq >= 0 &&
      seq < 9007199254740991 &&
      seq !== docSeq
    ) {
      docSeq = seq;
      // Hand the sequence back in meta (Rust requires exact equality with
      // t.doc_seq). Ordinary reportMeta/send: NOT allowEarly, so a pre-load
      // report is dropped and never cancels Chromium's pending load event.
      try { reportMeta(); } catch (e) {}
    }
  }

  // The website icon this page declares, for the tab and the bookmarks bar.
  // `rel~="icon"` takes "icon" and "shortcut icon", not "apple-touch-icon".
  // Of several, a small one is preferred: a tab shows 16px, and a 512px
  // splash icon is a lot of bytes for that. The host reduces it to what it
  // may load; an empty string means the page declares none.
  function pageIcon() {
    var links = document.querySelectorAll('link[rel~="icon"][href]');
    var first = "";
    for (var i = 0; i < links.length; i++) {
      var href = links[i].href;
      if (!href) continue;
      if (!first) first = href;
      var size = /(\d+)x\d+/i.exec(links[i].getAttribute("sizes") || "");
      if (size && +size[1] <= 48) return href;
    }
    return first;
  }

  // One meta report of the CURRENT document. `opts.leaving` marks the
  // pagehide fallback; `opts.allowEarly` bypasses the pre-load guard of
  // `send()`.
  function reportMeta(opts) {
    opts = opts || {};
    // `loading` is the real state of the LOAD, not `readyState === "loading"`:
    // at `interactive` the DOM is parsed but subresources are still coming,
    // and the tab's spinner has to keep spinning for those. `ready` is the
    // separate signal that the DOM is usable — the engine re-applies its
    // per-page automation capture and linkage on it, not on `load`.
    // `needArm` asks for shortcut tickets when there are none left.
    // The report travels as a pseudo-URL query (`xbr-internal://meta?d=…`):
    // an unbounded title / inline icon can push it past the URL length limit
    // and make the whole report fail (including automation re-application).
    // Match the engine's own sanitize limits here.
    var title = document.title || "";
    if (title.length > 200) title = title.slice(0, 200);
    var icon = pageIcon() || "";
    if (icon.indexOf("data:") === 0) {
      if (icon.length > 8192) icon = "";
    } else if (icon.length > 2048) {
      icon = "";
    }
    var reportOps = !opts.leaving ? pendingMetaOps.slice() : [];
    var reportEventAt = opts.leaving ? 0 : pendingMetaEventAt;
    if (!opts.leaving) {
      pendingMetaOps = [];
      pendingMetaEventAt = 0;
    }
    var payload = {
      title: title,
      url: location.href,
      icon: icon,
      loading: document.readyState !== "complete",
      ready: document.readyState !== "loading",
      leaving: !!opts.leaving,
      needArm: shortcutAt >= shortcutTickets.length,
      docSeq: docSeq,
      automationOn: automationOn,
      linkageOn: linkageEnabled,
    };
    if (reportOps.length) {
      payload.historyOps = reportOps;
      payload.historyEventAt = reportEventAt;
    }
    var sent = send("meta", payload, !!opts.allowEarly || earlyMetaSent);
    if (!sent && !opts.leaving) {
      // Pre-load send() was dropped to protect window load; keep the queued
      // history ops (oldest first) so the load / early report carries them.
      pendingMetaOps = reportOps.concat(pendingMetaOps).slice(0, 200);
      pendingMetaEventAt = Math.max(reportEventAt, pendingMetaEventAt);
    }
    if (sent && document.readyState === "complete" && !opts.leaving) loadReported = true;
    if (sent && opts.allowEarly) earlyMetaSent = true;
    return sent;
  }

  // How long after DOMContentLoaded the bridge waits for `load` before
  // reporting anyway — the same 20s at which the engine itself stops waiting
  // and clears the tab's spinner (`schedule_loading_safety_net`).
  var EARLY_META_DELAY_MS = 20000;
  // How recently a subresource must have finished for the page to count as
  // still loading.
  var EARLY_META_QUIET_MS = 5000;

  // When the last subresource finished loading (0 = none observed). Nothing
  // in the platform says whether a `load` is still pending, so progress is
  // all there is to go by when telling a stuck document from a slow one.
  var lastResourceTime = 0;
  (function () {
    try {
      if (typeof PerformanceObserver !== "function") return;
      new PerformanceObserver(function (list) {
        var entries = list.getEntries();
        for (var i = 0; i < entries.length; i++) {
          // The page's own API traffic (polling, telemetry, playback) says
          // nothing about its load; subresources do.
          var kind = entries[i].initiatorType;
          if (kind !== "fetch" && kind !== "xmlhttprequest") {
            lastResourceTime = Date.now();
          }
        }
      }).observe({ entryTypes: ["resource"] });
    } catch (e) {}
  })();

  // Whether the document's load is still making progress.
  function loadProgressing() {
    if (Date.now() - lastResourceTime < EARLY_META_QUIET_MS) return true;
    var images = document.images;
    for (var i = 0; i < images.length && i < 500; i++) {
      if (!images[i].complete) return true;
    }
    return false;
  }

  // Fallback for a document whose `load` never fires (a subresource hanging
  // forever). Without it NO report left the page: the address bar kept the
  // typed URL, the title stayed the hostname, automation capture was never
  // re-applied, and the page never reached history.
  //
  // It deliberately accepts the pre-load guard's cost (see `send`) — and so
  // only for a document that is as good as done waiting: past the engine's
  // own 20s, AND no longer making progress. A slow page that is still
  // loading subresources is left alone at every check; only one that has
  // stopped making progress without ever reaching `load` gets reported.
  function scheduleEarlyMetaReport() {
    setTimeout(function check() {
      // `load` arrived in the meantime: its own handler has reported.
      if (document.readyState === "complete") return;
      if (loadProgressing()) {
        setTimeout(check, EARLY_META_QUIET_MS);
        return;
      }
      reportMeta({ allowEarly: true });
    }, EARLY_META_DELAY_MS);
  }

  // --- helpers --------------------------------------------------------------

  function attrValue(el, name) {
    if (!el) return null;
    try {
      if (NAT.getAttribute) return nativeCall(NAT.getAttribute, el, name);
      return el.getAttribute ? el.getAttribute(name) : null;
    } catch (e) {
      return null;
    }
  }

  function styleHidden(st) {
    if (!st) return true;
    if (st.display === "none" || st.visibility === "hidden") return true;
    var op = st.opacity;
    return op !== "" && op !== undefined && op !== null && numOf(op) === 0;
  }

  function isDisabled(el) {
    if (!el || el.nodeType !== 1) return false;
    var cssChecked = false;
    try {
      if (NAT.matches) {
        cssChecked = true;
        if (nativeCall(NAT.matches, el, ":disabled")) return true;
      }
    } catch (e) {}
    if (attrValue(el, "aria-disabled") === "true") return true;
    var tag = el.tagName;
    if (tag === "OPTION") {
      var op = el.parentElement;
      if (op && op.tagName === "OPTGROUP" && (op.disabled || attrValue(op, "disabled") !== null)) {
        return true;
      }
    }
    if (!cssChecked) {
      // Fallback when :disabled matching is unavailable: walk fieldset /
      // optgroup ancestors explicitly.
      var p = el.parentElement;
      while (p) {
        if ((p.tagName === "OPTGROUP" || p.tagName === "FIELDSET") &&
            (p.disabled || attrValue(p, "disabled") !== null)) {
          return true;
        }
        p = p.parentElement;
      }
    }
    return false;
  }

  function isContentEditableEl(el) {
    if (!el) return false;
    if (el.isContentEditable === true) return true;
    var ce = attrValue(el, "contenteditable");
    if (ce === null || ce === "false") return false;
    ce = strOf(ce).toLowerCase();
    return ce === "" || ce === "true" || ce === "plaintext-only";
  }

  function ceTextOf(el) {
    var t = el && el.textContent != null ? strOf(el.textContent) : "";
    if (!t && el && typeof el.innerText === "string") t = el.innerText;
    return t.replace(/\r\n/g, "\n");
  }

  var TEXT_INPUT_TYPES = {
    text: true, search: true, url: true, tel: true, email: true,
    password: true, number: true,
  };

  function isTextInputControl(el) {
    if (!el || el.nodeType !== 1) return false;
    if (isContentEditableEl(el)) return true;
    var tag = el.tagName;
    if (tag === "TEXTAREA") return true;
    if (tag !== "INPUT") return false;
    var t = strOf(el.type || attrValue(el, "type") || "text").toLowerCase();
    return nativeCall(NAT.hasOwn, TEXT_INPUT_TYPES, t) && TEXT_INPUT_TYPES[t] === true;
  }

  function visible(el) {
    if (!el || !el.isConnected) return false;
    var rs = el.getBoundingClientRect();
    if (rs.width === 0 || rs.height === 0) return false;
    var w = el.ownerDocument.defaultView;
    var style = nativeCall(NAT.getComputedStyle, w, el);
    if (styleHidden(style)) return false;
    // Hidden containers hide their children too (the element's own computed
    // style doesn't reveal an ancestor's display:none / visibility:hidden —
    // nor an ancestor's opacity:0, which fades whole subtrees out while
    // leaving hit-testing tricks alive). `parentElement` stops at a shadow
    // boundary, so a shadow host with opacity:0 used to slip through: the
    // control was indexed, a synthetic click reached it, and the real-input
    // fallback landed on whatever was behind it.
    var p = el.parentElement || (el.getRootNode && el.getRootNode().host) || null;
    while (p) {
      var pw = p.ownerDocument && p.ownerDocument.defaultView ? p.ownerDocument.defaultView : w;
      var ps = nativeCall(NAT.getComputedStyle, pw, p);
      if (styleHidden(ps)) return false;
      if (p === el.ownerDocument.documentElement) break;
      p = p.parentElement || (p.getRootNode && p.getRootNode().host) || null;
    }
    // Inside a same-origin iframe the element's own frame-local rect can look
    // fine while the iframe itself (or an ancestor of that iframe in the outer
    // document) is display:none / visibility:hidden / opacity:0 or zero-sized.
    var fr = w.frameElement;
    while (fr) {
      var frs = fr.getBoundingClientRect();
      if (frs.width === 0 || frs.height === 0) return false;
      var fw = fr.ownerDocument.defaultView;
      if (styleHidden(nativeCall(NAT.getComputedStyle, fw, fr))) return false;
      var fp = fr.parentElement;
      while (fp) {
        var fps = nativeCall(NAT.getComputedStyle, fw, fp);
        if (styleHidden(fps)) return false;
        if (fp === fr.ownerDocument.documentElement) break;
        fp = fp.parentElement || (fp.getRootNode && fp.getRootNode().host) || null;
      }
      fr = fw.frameElement;
    }
    return true;
  }

  function textOf(el) {
    var t = (el.innerText || el.textContent || "").trim();
    if (t.length > 80) t = t.slice(0, 77) + "...";
    return t;
  }

  // A short human label for an element, preferring aria/name attributes.
  // Capped at source (M37) and read through native getAttribute (H02).
  function nameOf(el) {
    var n = (
      getAttr(el, "aria-label") ||
      getAttr(el, "title") ||
      getAttr(el, "placeholder") ||
      getAttr(el, "alt") ||
      ""
    ).trim();
    return n.length > 300 ? n.slice(0, 297) + "..." : n;
  }

  function roleOf(el) {
    var tag = el.tagName.toLowerCase();
    var role = el.getAttribute("role");
    if (role) return role;
    if (tag === "a") return "link";
    if (tag === "button") return "button";
    if (tag === "input" || tag === "textarea" || tag === "select")
      return "input";
    return tag;
  }

  // Human-facing label for a form control: associated <label> (for= or
  // wrapping), aria-labelledby text, then aria-label. Falls back to "" (the
  // placeholder is already reported separately). Computed for the model so it
  // can pick the right field on form-heavy pages without guessing.
  function labelOf(el) {
    var doc = el.ownerDocument;
    var lb = el.getAttribute("aria-labelledby");
    if (lb) {
      var parts = lb.split(/\s+/).map(function (id) {
        var n = doc.getElementById(id);
        return n ? (n.innerText || n.textContent || "").trim() : "";
      }).filter(Boolean);
      if (parts.length) return parts.join(" ").slice(0, 80);
    }
    var aria = (el.getAttribute("aria-label") || "").trim();
    if (aria) return aria.slice(0, 80);
    try {
      if (el.labels && el.labels.length) {
        var t = (el.labels[0].innerText || "").trim();
        if (t) return t.slice(0, 80);
      }
    } catch (e) {}
    if (el.id) {
      var lab = doc.querySelector('label[for="' + CSSescape(el.id) + '"]');
      if (lab) return (lab.innerText || "").trim().slice(0, 80);
    }
    var wrap = el.closest ? el.closest("label") : null;
    if (wrap) return (wrap.innerText || "").trim().slice(0, 80);
    return "";
  }

  function CSSescape(s) {
    if (window.CSS && CSS.escape) return CSS.escape(s);
    return nativeCall(NAT.strReplace, strOf(s), /["\\\]]/g, "\\$&");
  }

  // Recursively collect actionable elements, piercing shadow roots and walking
  // into same-origin iframes (cross-origin frames stay opaque — the browser
  // security model forbids touching them from the top frame). `budget` caps the
  // total; each iframe additionally gets its own small share so one huge
  // embedded document can't starve the main page.
  function collectActionable(root, out, framePath, budget) {
    // A just-created srcdoc/blank iframe may have no documentElement yet —
    // treat it as empty instead of letting getState() throw (which surfaces
    // as a null state to the caller).
    if (!root) return out;
    var nodes;
    try {
      nodes = root.querySelectorAll(ACTIONABLE);
    } catch (e) {
      nodes = [];
    }
    for (var i = 0; i < nodes.length; i++) {
      var el = nodes[i];
      if (budget.used >= budget.max) break;
      if (isDisabled(el) || attrValue(el, "aria-hidden") === "true")
        continue;
      var isFileInput = el.tagName === "INPUT" && el.type === "file";
      // Hidden file inputs stay actionable (the upload tool targets them).
      if (!visible(el) && !isFileInput) continue;
      pushOf(out, el);
      budget.used++;
      weakSet(frameOf, el, framePath);
    }
    // Pierce EVERY open shadow root under this tree, not just those of
    // actionable hosts: component sites put their buttons inside
    // <my-card>/<x-foo> shadow roots whose host tag matches nothing in
    // ACTIONABLE, so those controls used to be invisible to the agent.
    // TreeWalker does not cross shadow boundaries itself — each root is
    // visited by the recursive call. Scan-capped so a pathological DOM can't
    // stall get_state().
    try {
      var walkerDoc = root.ownerDocument || root;
      if (walkerDoc.createTreeWalker && typeof NodeFilter !== "undefined") {
        var walker = walkerDoc.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, null);
        var scanned = 0;
        var node = walker.nextNode();
        while (node && scanned < 20000 && budget.used < budget.max) {
          scanned++;
          if (node.shadowRoot) collectActionable(node.shadowRoot, out, framePath, budget);
          node = walker.nextNode();
        }
      }
    } catch (e) {}
    var frames = root.querySelectorAll("iframe");
    for (var i = 0; i < frames.length && budget.used < budget.max; i++) {
      var fdoc = null;
      try {
        fdoc = frames[i].contentDocument;
      } catch (e) {
        fdoc = null; // cross-origin — not reachable
      }
      if (fdoc && fdoc.documentElement) {
        weakSet(frameOf, frames[i], framePath);
        var sub = framePath ? framePath + "/" + i : strOf(i);
        var subBudget = { used: 0, max: Math.min(60, budget.max - budget.used) };
        collectActionable(fdoc.documentElement, out, sub, subBudget);
        budget.used += subBudget.used;
      }
    }
    return out;
  }

  // --- active control (driven by Rust eval) ---------------------------------

  // A stable identity signature for an element: content + role + a short DOM
  // path (ancestor tags + sibling index, up to 3 levels) + the frame path.
  // Deliberately free of coordinates — scrolling or layout shifts must not
  // change it (the frame prefix keeps same-shape elements in different frames
  // from colliding).
  function sigOf(el) {
    var path = [];
    var p = el.parentElement;
    while (p && p !== el.ownerDocument.documentElement && path.length < 3) {
      var idx = 0;
      for (var s = p.previousElementSibling; s; s = s.previousElementSibling) idx++;
      pushOf(path, p.tagName + "#" + idx);
      p = p.parentElement;
    }
    nativeCall(NAT.arrReverse, path);
    return nativeCall(NAT.arrJoin, [
      weakGet(frameOf, el) || "",
      el.tagName,
      roleOf(el),
      nameOf(el),
      textOf(el),
      el.tagName.toLowerCase() === "a" ? getAttr(el, "href") || "" : "",
      nativeCall(NAT.arrJoin, path, "/"),
    ], "\u0001");
  }

  // Interactive-ness rank for dedupe collisions: a real control beats a
  // decorative wrapper that happens to share its signature.
  function interactivityScore(el) {
    var tag = el.tagName.toLowerCase();
    var role = el.getAttribute("role") || "";
    if (tag === "button" || tag === "input" || tag === "select" || tag === "textarea")
      return 3;
    if (role === "button" || role === "menuitem" || role === "tab" || role === "checkbox")
      return 2;
    if (tag === "a") return 1;
    return 0;
  }

  // Element box in TOP-DOCUMENT page coordinates: its cumulative TOP-viewport
  // rectangle plus ONLY the top window's native scroll offsets. Inner frame
  // rects are already relative to their own (already-scrolled) viewports —
  // adding inner window.scrollY on top double-counted inner frame scrolling
  // and made mouse_click(x, y) land one inner-scroll below the target.
  function pageRectOf(el) {
    var vr = viewportRectOf(el);
    var m = viewportMetrics();
    return {
      left: vr.left + m.sx,
      top: vr.top + m.sy,
      width: vr.width,
      height: vr.height,
    };
  }

  // Element box in TOP-viewport coordinates (screenshot grounding and page
  // coordinates before the top scroll). Stack each frame element's viewport
  // box (plus its inner border clientLeft/clientTop, where the child document
  // viewport begins) — NEVER add inner window scroll offsets.
  function viewportRectOf(el) {
    var r = nativeRect(el);
    var left = r.left;
    var top = r.top;
    var fr = el.ownerDocument.defaultView.frameElement;
    while (fr) {
      var ir = nativeRect(fr);
      left += ir.left + (fr.clientLeft || 0);
      top += ir.top + (fr.clientTop || 0);
      fr = fr.ownerDocument.defaultView.frameElement;
    }
    return { left: left, top: top, width: r.width, height: r.height };
  }

  // De-duplicate collected elements (nested interactive wrappers, repeated
  // entries) and cap the list at MAX_ELEMENTS, preferring viewport-visible
  // elements so the model sees the most relevant interactables first.
  function dedupeAndCap(els) {
    var seen = newDict();
    var out = [];
    for (var i = 0; i < els.length; i++) {
      var el = els[i];
      // Signature: tag+role+name+text+href+coarse position so nearly-identical
      // stacked elements collapse into one. Buckets use PAGE coordinates so
      // scrolling doesn't change dedupe results between rounds.
      var pr = pageRectOf(el);
      var sig = nativeCall(NAT.arrJoin, [
        el.tagName,
        roleOf(el),
        nameOf(el),
        textOf(el),
        el.tagName.toLowerCase() === "a" ? getAttr(el, "href") || "" : "",
        nativeCall(NAT.round, Math, pr.left / 4),
        nativeCall(NAT.round, Math, pr.top / 4),
      ], "\u0001");
      var score = interactivityScore(el);
      if (seen[sig] !== undefined) {
        // Collision: keep the more actionable element (button > link > wrapper).
        if (score > seen[sig].score) {
          seen[sig] = { score: score, el: el };
        }
        continue;
      }
      seen[sig] = { score: score, el: el };
    }
    var seenKeys = ownKeys(seen);
    for (var k = 0; k < seenKeys.length; k++) {
      var entry = seen[seenKeys[k]];
      if (entry && entry.el) pushOf(out, entry.el);
    }
    if (out.length <= MAX_ELEMENTS) return out;
    var vw = window.innerWidth;
    var vh = window.innerHeight;
    var inView = [];
    var outView = [];
    for (var i = 0; i < out.length; i++) {
      var rr = viewportRectOf(out[i]);
      // viewportRectOf returns {left, top, width, height} — visibility is
      // "box intersects the viewport", so test top+height / left+width.
      if (rr.top < vh && rr.top + rr.height > 0 && rr.left < vw && rr.left + rr.width > 0) {
        pushOf(inView, out[i]);
      } else {
        pushOf(outView, out[i]);
      }
    }
    return nativeCall(NAT.arrSlice, nativeCall(NAT.arrConcat, inView, outView), 0, MAX_ELEMENTS);
  }

  // Assign (mostly stable) numeric ids to all actionable elements; returns
  // count. Rebuilds the id → element map so actions can reach shadow-DOM
  // targets too. An element keeps its previous id when its signature matches
  // an entry from the last round within 32px of its old page position.
  function index() {
    // Clear stale attributes through the map (reaches shadow DOM, which a
    // document.querySelectorAll can't), so a leftover data-xb-id can never
    // misroute a byId() lookup.
    mapForEach(idMap, function (el) {
      try { removeAttrNative(el, DATA_ATTR); } catch (e) {}
    });
    mapClear(idMap);
    var els = dedupeAndCap(
      collectActionable(document.documentElement, [], "", { used: 0, max: 240 })
    );
    var nextSeen = newDict();
    var ids = [];
    var sigs = [];
    var prs = [];
    var counts = newDict(); // signature -> count in THIS round
    var i, j, el, sig, pr;
    for (i = 0; i < els.length; i++) {
      el = els[i];
      sig = sigOf(el);
      pushOf(sigs, sig);
      pushOf(prs, pageRectOf(el));
      pushOf(ids, null);
      counts[sig] = nativeCall(NAT.hasOwn, counts, sig) ? counts[sig] + 1 : 1;
    }
    // Pass 1: exact node identity — an element keeps its id across DOM reorder
    // (swapping two identical-label buttons never swaps their ids onto each
    // other's nodes).
    for (i = 0; i < els.length; i++) {
      var prev1 = lastSeen[sigs[i]] || [];
      for (j = 0; j < prev1.length; j++) {
        var rec1 = prev1[j];
        if (!rec1.used && rec1.el === els[i]) {
          ids[i] = rec1.id;
          rec1.used = true;
          break;
        }
      }
    }
    // Pass 2: position tolerance fallback ONLY when the signature is unique
    // in BOTH the previous round and the current round (e.g. a framework
    // replaced the single node's DOM element). Multiple same-signature
    // candidates NEVER match each other by 32px proximity.
    for (i = 0; i < els.length; i++) {
      if (ids[i] !== null || counts[sigs[i]] !== 1) continue;
      var prev2 = lastSeen[sigs[i]] || [];
      if (prev2.length !== 1) continue;
      var rec2 = prev2[0];
      if (rec2.used) continue;
      if (nativeCall(NAT.abs, Math, rec2.px - prs[i].left) <= 32 &&
          nativeCall(NAT.abs, Math, rec2.py - prs[i].top) <= 32) {
        ids[i] = rec2.id;
        rec2.used = true;
      }
    }
    for (i = 0; i < els.length; i++) {
      el = els[i];
      sig = sigs[i];
      pr = prs[i];
      var id = ids[i];
      if (id === null) {
        idCounter++;
        id = strOf(idCounter);
      }
      setAttrNative(el, DATA_ATTR, id);
      mapSet(idMap, id, el);
      var bucket = nextSeen[sig];
      if (!bucket) { bucket = []; nextSeen[sig] = bucket; }
      pushOf(bucket, { id: id, el: el, px: pr.left, py: pr.top, used: false });
    }
    lastSeen = nextSeen;
    return { indexed: els.length };
  }

  // Build the compact state the LLM reasons over. Wrapped so a page that's in
  // a weird mid-navigation/mutation state (e.g. a just-created iframe) reports
  // its error instead of throwing through the eval (which surfaces as null).
  function getState() {
    try {
      return getStateInner();
    } catch (e) {
      return { error: "getState: " + strOf((e && e.message) || e) };
    }
  }

  // --- page regions (v9) ------------------------------------------------------
  // A coarse layout skeleton (landmarks: header/nav/main/aside/footer/form…)
  // so the model first scans the page SHAPE, then zooms into one region via
  // zoom_region when it needs the full element list there (elements in a huge
  // list/table region routinely exceed the global cap).
  var REGION_SEL =
    'header, nav, main, aside, footer, form, [role="banner"], [role="navigation"], ' +
    '[role="main"], [role="contentinfo"], [role="complementary"], [role="search"], ' +
    '[role="region"], [role="form"], [role="dialog"]';
  var REGION_TAG_ROLES = {
    header: "banner", nav: "navigation", main: "main",
    aside: "complementary", footer: "contentinfo", form: "form",
  };
  var lastRegions = []; // [{regionId, role, label, rect:{x,y,w,h}, el}]

  function computeRegions() {
    lastRegions = [];
    var nodes;
    try { nodes = document.querySelectorAll(REGION_SEL); } catch (e) { nodes = []; }
    for (var i = 0; i < nodes.length && lastRegions.length < 12; i++) {
      var el = nodes[i];
      if (el === document.body || el === document.documentElement) continue;
      if (!visible(el)) continue;
      var r = el.getBoundingClientRect();
      if (r.width < 40 || r.height < 24) continue;
      var regionTag = el.tagName.toLowerCase();
      var role =
        el.getAttribute("role") ||
        (hasOwnKey(REGION_TAG_ROLES, regionTag) ? REGION_TAG_ROLES[regionTag] : "") ||
        "region";
      var label = (el.getAttribute("aria-label") || el.getAttribute("title") || "").trim();
      pushOf(lastRegions, {
        regionId: "r" + (lastRegions.length + 1),
        role: role,
        label: label.slice(0, 60),
        rect: {
          x: nativeCall(NAT.round, Math, r.left), y: nativeCall(NAT.round, Math, r.top),
          w: nativeCall(NAT.round, Math, r.width), h: nativeCall(NAT.round, Math, r.height),
        },
        el: el,
      });
    }
    return lastRegions;
  }

  // Smallest containing region wins (a nav inside the header reports "nav",
  // not the banner around it).
  function regionIdOf(vx, vy) {
    var best = null;
    var bestArea = Infinity;
    for (var i = 0; i < lastRegions.length; i++) {
      var rg = lastRegions[i].rect;
      if (vx >= rg.x && vx <= rg.x + rg.w && vy >= rg.y && vy <= rg.y + rg.h) {
        var area = rg.w * rg.h;
        if (area < bestArea) { bestArea = area; best = lastRegions[i].regionId; }
      }
    }
    return best;
  }

  // Assign a fresh id to an element that index() didn't reach (beyond the
  // global cap) — used by zoomRegion so off-cap elements stay actionable.
  function ensureId(el) {
    var id = attrValue(el, DATA_ATTR);
    if (id && mapGet(idMap, id) === el) return strOf(id);
    idCounter++;
    id = strOf(idCounter);
    setAttrNative(el, DATA_ATTR, id);
    mapSet(idMap, id, el);
    return id;
  }

  // Full element inventory for ONE region, bypassing the global cap: every
  // actionable element inside the region gets an id and appears in the list.
  function zoomRegion(regionId) {
    // NOTE: do NOT call index() here. index() wipes data-xb-id off every
    // element in idMap (including the off-cap ids ensureId minted on a previous
    // zoom), so calling it first made every zoom hand out brand-new ids and
    // orphaned the model's earlier ids. computeRegions() re-scans the DOM on
    // its own; ensureId reuses any still-valid id/attribute below.
    computeRegions();
    var region = null;
    for (var i = 0; i < lastRegions.length; i++) {
      if (lastRegions[i].regionId === strOf(regionId)) { region = lastRegions[i]; break; }
    }
    if (!region) {
      return {
        ok: false,
        error: "region " + regionId + " not found; call get_state() for the current regions list",
        regions: lastRegions.map(function (r) {
          return { regionId: r.regionId, role: r.role, label: r.label };
        }),
      };
    }
    var els = [];
    collectActionable(region.el, els, weakGet(frameOf, region.el) || "", { used: 0, max: 300 });
    var items = [];
    for (var j = 0; j < els.length; j++) {
      var el = els[j];
      var id = ensureId(el);
      var pr = pageRectOf(el);
      var vr = viewportRectOf(el);
      var tag = el.tagName.toLowerCase();
      var item = {
        id: id, tag: tag, role: roleOf(el), name: nameOf(el), text: textOf(el),
        x: Math.round(pr.left), y: Math.round(pr.top),
        vx: Math.round(vr.left), vy: Math.round(vr.top),
        width: Math.round(vr.width), height: Math.round(vr.height),
      };
      if (tag === "input" || tag === "textarea" || tag === "select") {
        item.label = labelOf(el);
        // A filled-in password shows as a mask, so "empty" and "typed" stay
        // tellable without echoing the credential (see PASSWORD_MASK).
        item.value = isPassword(el)
          ? (el.value ? PASSWORD_MASK : "")
          : short(el.value);
      }
      pushOf(items, item);
    }
    return {
      ok: true,
      region: { regionId: region.regionId, role: region.role, label: region.label },
      count: items.length,
      elements: items,
      text: (region.el.innerText || "").slice(0, 1500),
    };
  }

  function getStateInner() {
    index();
    computeRegions();
    var items = [];
    mapForEach(idMap, function (el, id) {
      // Page coordinates (window scroll + iframe chain; getBoundingClientRect
      // already includes container scrolls) for human-mode real-mouse
      // targeting; vx/vy viewport coordinates map 1:1 onto screenshots
      // (which only show the viewport).
      var pr = pageRectOf(el);
      // Top-viewport box — for iframe elements the frame chain is added so
      // vx/vy still map 1:1 onto screenshots and annotation boxes.
      var vr = viewportRectOf(el);
      var tag = el.tagName.toLowerCase();
      var item = {
        id: id,
        tag: tag,
        role: roleOf(el),
        name: nameOf(el),
        text: textOf(el),
        type: el.getAttribute("type") || "",
        href: tag === "a" ? el.getAttribute("href") || "" : "",
        // Element position in page coordinates (human-mode mouse targeting).
        x: Math.round(pr.left),
        y: Math.round(pr.top),
        // Element position in viewport coordinates (screenshot grounding:
        // screenshots only capture the visible viewport).
        vx: Math.round(vr.left),
        vy: Math.round(vr.top),
        width: Math.round(vr.width),
        height: Math.round(vr.height),
      };
      var fr = weakGet(frameOf, el);
      if (fr) item.frame = fr;
      // Containing layout region (v9): r1..r12 from the regions skeleton.
      var rid = regionIdOf(Math.round(vr.left + vr.width / 2), Math.round(vr.top + vr.height / 2));
      if (rid) item.region = rid;
      // Associated human label for form controls (v9).
      if (tag === "input" || tag === "textarea" || tag === "select") {
        var lab = labelOf(el);
        if (lab) item.label = lab;
      }
      // Interaction state so the model doesn't try to click/fill dead controls.
      if (isDisabled(el)) item.disabled = true;
      if (el.getAttribute("aria-expanded") !== null)
        item.ariaExpanded = el.getAttribute("aria-expanded");
      // Current form state so the model knows what's typed/checked already.
      if (tag === "input" || tag === "textarea" || tag === "select") {
        // A filled-in password shows as a mask, so "empty" and "typed" stay
        // tellable without echoing the credential (see PASSWORD_MASK).
        item.value = isPassword(el)
          ? (el.value ? PASSWORD_MASK : "")
          : short(el.value);
        if (el.readOnly) item.readOnly = true;
        var ph = el.getAttribute("placeholder");
        if (ph) item.placeholder = ph;
      }
      if (el.type === "checkbox" || el.type === "radio") {
        item.checked = !!el.checked;
      }
      if (tag === "option") {
        item.selected = !!el.selected;
      }
      pushOf(items, item);
    });
    var out = {
      url: location.href,
      title: (document.title || "").slice(0, 200),
      // The visible body text, capped to keep prompt size sane.
      text: (document.body && document.body.innerText ? document.body.innerText : "")
        .slice(0, 2000),
      // Scroll offsets + device pixel ratio: human-like (real mouse/keyboard)
      // mode converts these page coordinates to screen coordinates. Screenshot
      // pixels = CSS px × dpr (annotations are drawn at dpr scale).
      scrollX: viewportMetrics().sx,
      scrollY: viewportMetrics().sy,
      dpr: viewportMetrics().dpr,
      // Responsive context (desktop vs mobile layout detection).
      viewport: { w: window.innerWidth, h: window.innerHeight },
      elements: items,
    };
    // Layout skeleton (v9): landmarks the model can zoom into via zoom_region.
    if (lastRegions.length) {
      out.regions = lastRegions.map(function (r) {
        var o = { regionId: r.regionId, role: r.role, rect: r.rect };
        if (r.label) o.label = r.label;
        return o;
      });
    }
    // Recent page failures so the agent notices broken JS / failed requests
    // without explicitly polling. Only populated while automation mode is on.
    // Keys are always present (empty arrays when nothing failed) so the model
    // can rely on the shape.
    var errs = consoleBuffer
      .filter(function (m) { return m.level === "error"; })
      .slice(-5)
      .map(function (m) { return m.text; });
    out.consoleErrors = errs;
    var fails = networkBuffer
      .filter(function (m) { return m.failed; })
      .slice(-5)
      .map(function (m) { return { url: m.url, status: m.status }; });
    out.failedRequests = fails;
    // CAPTCHA / bot-challenge wall detection (v9): when present, the model
    // should STOP and report it needs a human instead of blind-clicking.
    // Cached ~1.5s gated by domVersion: detectObstacle walks every same-origin
    // iframe + script tag, which is O(DOM) on a page with many frames — getState
    // can run several times per second during a tight action loop, and the
    // wall state rarely changes mid-fight.
    if (obstacleCache.version !== domVersion || Date.now() - obstacleCache.time > 1500) {
      obstacleCache.result = detectObstacle();
      obstacleCache.time = Date.now();
      obstacleCache.version = domVersion;
    }
    var obs = obstacleCache.result;
    if (obs.blocked) out.obstacles = obs.obstacles;
    // DOM delta since the previous getState() — lets the agent see whether its
    // click/fill actually changed the page (v8, automation mode only).
    out.changes = takeChanges();
    return out;
  }

  function byId(id) {
    id = strOf(id);
    // The map reaches shadow-root elements querySelector can't see. No
    // querySelector fallback here: a stale data-xb-id attribute could point at
    // an element that is no longer in the state list — better to fail loudly
    // and let the engine refresh the state than to click the wrong element.
    var el = mapGet(idMap, id);
    if (el && el.isConnected) return el;
    return null;
  }

  // Stale-id self-heal: when an action's element vanished, attach the freshest
  // actionable candidates (with their CURRENT ids) to the error so the model
  // can retry in the same round instead of burning one on get_state().
  function notFound(id) {
    var els = [];
    try {
      collectActionable(document.documentElement, els, "", { used: 0, max: 14 });
    } catch (e) {
      /* keep whatever we collected */
    }
    var fresh = [];
    for (var i = 0; i < els.length; i++) {
      // Only ids the ENGINE minted: a page can stamp `data-xb-id="7"` on its
      // own element, and reporting that as a "fresh id" would point the model
      // at a different control than byId("7") resolves to.
      var eid = els[i].getAttribute(DATA_ATTR);
      if (!eid || mapGet(idMap, eid) !== els[i]) continue;
      pushOf(fresh, { id: eid, tag: els[i].tagName.toLowerCase(), text: textOf(els[i]) });
    }
    return {
      ok: false,
      error: "element " + id + " not found (page updated; call getState() for fresh ids)",
      freshIds: fresh,
    };
  }

  // Only button-like INPUT values are labels ("删除" on <input type=submit>);
  // echoing arbitrary input values leaks passwords/hidden tokens and misfires
  // danger keywords on ordinary text field contents.
  // Form action is only a click target for a real submit/image control;
  // inheriting <form action="/delete"> onto type="button" makes a harmless
  // Cancel button look like a destructive submit to the danger gate.
  function formSubmitAction(el) {
    var tag = el.tagName;
    var typeAttr = getAttr(el, "type");
    var type = (typeAttr || (tag === "BUTTON" ? "submit" : "text")).toLowerCase();
    var isSubmit = tag === "BUTTON"
      ? type === "submit"
      : (tag === "INPUT" && (type === "submit" || type === "image"));
    if (!isSubmit) return "";
    var own = getAttr(el, "formaction");
    if (own) return own;
    try {
      return (el.form && getAttr(el.form, "action")) || "";
    } catch (e) {
      return "";
    }
  }

  function inputButtonLabel(el) {
    if (!el || el.tagName !== "INPUT" || isPassword(el)) return "";
    var type = (getAttr(el, "type") || "text").toLowerCase();
    return type === "submit" || type === "button" || type === "reset" ? (el.value || "") : "";
  }

  // Lower-cased label + href of an indexed element — the engine's danger check
  // uses this so shadow-DOM targets are inspected too (byId, not querySelector).
  // Third element = whether the element still exists in the current index.
  function targetInfo(id) {
    var el = byId(id);
    if (!el) return ["", "", false];
    // Cross open shadow boundaries so a light-DOM <a href="/account/delete">
    // wrapping a custom element still marks its shadow button as dangerous (R-009).
    var link = composedClosest(el, "a[href]");
    var parts = [];
    var labelParts = [
      gateInnerText(el),
      getAttr(el, "aria-label"),
      getAttr(el, "title"),
      inputButtonLabel(el),
    ];
    for (var li = 0; li < labelParts.length; li++) {
      if (labelParts[li]) pushOf(parts, labelParts[li]);
    }
    var label = nativeCall(NAT.arrJoin, parts, " ").toLowerCase();
    var href = (
      (link && getAttr(link, "href")) ||
      getAttr(el, "href") ||
      formSubmitAction(el) ||
      ""
    ).toLowerCase();
    return [label, href, true];
  }

  function pointInDoc(doc, vx, vy) {
    if (NAT.elementFromPoint) {
      try { return nativeCall(NAT.elementFromPoint, doc, vx, vy); } catch (e) { return null; }
    }
    // Fallback only on engines where Document.prototype.elementFromPoint did
    // not exist at bridge init (e.g. jsdom tests supplying their own hit-test).
    try {
      return typeof doc.elementFromPoint === "function" ? doc.elementFromPoint(vx, vy) : null;
    } catch (e) { return null; }
  }

  function shadowPointIn(sr, vx, vy) {
    if (NAT.shadowElementFromPoint) {
      try { return nativeCall(NAT.shadowElementFromPoint, sr, vx, vy); } catch (e) {}
    }
    try {
      return typeof sr.elementFromPoint === "function" ? sr.elementFromPoint(vx, vy) : null;
    } catch (e) { return null; }
  }

  // Same-origin iframe + open Shadow DOM descent for the REAL-input danger
  // gate: a click inside an iframe or shadow root used to inspect only the
  // outer host (empty label), letting a "删除账户" button inside run unconfirmed.
  function elementFromPointDeep(doc, vx, vy, depth) {
    if (depth > 8 || !doc) return null;
    var hit = pointInDoc(doc, vx, vy);
    if (!hit) return null;
    if (hit.tagName === "IFRAME" || hit.tagName === "FRAME") {
      var sub = null;
      try {
        sub = hit.contentDocument;
      } catch (e) {
        return hit;
      }
      if (sub) {
        var r = nativeRect(hit);
        var inner = elementFromPointDeep(
          sub,
          vx - r.left - (hit.clientLeft || 0),
          vy - r.top - (hit.clientTop || 0),
          depth + 1
        );
        if (inner) return inner;
      }
      return hit;
    }
    // Descend through open shadow roots with the SAME viewport coordinates
    // (shadow root lives in this document's viewport coordinate space).
    var cur = hit;
    for (var d = 0; cur && d < 8; d++) {
      var sr = null;
      try { sr = cur.shadowRoot || null; } catch (e) { sr = null; }
      if (!sr) break;
      var shHit = shadowPointIn(sr, vx, vy);
      if (!shHit || shHit === cur) break;
      cur = shHit;
      if (cur.tagName === "IFRAME" || cur.tagName === "FRAME") {
        var subDoc = null;
        try { subDoc = cur.contentDocument || null; } catch (e) { subDoc = null; }
        if (subDoc) {
          var cr = nativeRect(cur);
          var subInner = elementFromPointDeep(
            subDoc,
            vx - cr.left - (cur.clientLeft || 0),
            vy - cr.top - (cur.clientTop || 0),
            depth + 1
          );
          if (subInner) return subInner;
        }
        break;
      }
    }
    return cur;
  }

  // Focus check in the element's OWN tree scope: does not descend into an
  // iframe or past a shadow boundary before comparing, so shadow inner inputs,
  // delegatesFocus hosts and <iframe> targets all report true when focused.
  function isElementFocused(el) {
    if (!el) return false;
    var root = el.getRootNode ? el.getRootNode() : el.ownerDocument;
    var active = (root && root.activeElement) || (el.ownerDocument && el.ownerDocument.activeElement);
    if (!active) return false;
    if (active === el || el.contains(active)) return true;
    if (el.shadowRoot && el.shadowRoot.activeElement) {
      var sa = el.shadowRoot.activeElement;
      if (sa === active || el.shadowRoot.contains(active)) return true;
    }
    return false;
  }

  function activeElementDeep(root, depth) {
    if (!root || depth > 8) return null;
    var el = root.activeElement;
    if (!el) return null;
    if (el.tagName === "IFRAME" || el.tagName === "FRAME") {
      var sub = null;
      try {
        sub = el.contentDocument;
      } catch (e) {}
      if (sub) {
        var inner = activeElementDeep(sub, depth + 1);
        if (inner) return inner;
      }
      return el;
    }
    if (el.shadowRoot && el.shadowRoot.activeElement) {
      var shadowInner = activeElementDeep(el.shadowRoot, depth + 1);
      if (shadowInner) return shadowInner;
    }
    return el;
  }

  // Same shape as targetInfo, but for the REAL-input tools, which carry page
  // coordinates (or nothing at all for the keyboard) instead of an element id.
  // The danger gate needs a label + href to judge; without this, mouse_click on
  // a "删除账户" button ran with no confirmation while click(element_id) on the
  // same button asked. `x`/`y` are PAGE pixels (what the element list reports);
  // null/null resolves the focused element instead (key_press / type_text).
  function elementInfoAt(x, y) {
    var el = null;
    if (x == null || y == null) {
      el = activeElementDeep(document, 0);
      if (!el || el === document.body || el === document.documentElement) {
        return ["", "", false];
      }
      // Cross-origin iframe focus is not inspectable from this document.
      if (el.tagName === "IFRAME" || el.tagName === "FRAME") {
        return ["", "", false];
      }
    } else {
      // Same snapshotted scroll offset the engine's to_screen uses: converting
      // with the live `window.pageXOffset` (replaceable by page script, like
      // scrollX) let a page make this gate judge point A while the real click
      // landed on B.
      var m = viewportMetrics();
      var vx = numOf(x) - m.sx;
      var vy = numOf(y) - m.sy;
      if (!nativeIsFinite(vx) || !nativeIsFinite(vy)) return ["", "", false];
      el = elementFromPointDeep(document, vx, vy, 0);
      if (!el) return ["", "", false];
      if (el.tagName === "IFRAME" || el.tagName === "FRAME") {
        return ["", "", false];
      }
      // The hit node is often a text/icon child — judge the control around it
      // (crossing open shadow boundaries via composed ancestors).
      var ctrl = composedClosest(
        el,
        'a[href], button, [role="button"], [role="link"], input, select, textarea, [onclick]'
      );
      if (ctrl) el = ctrl;
    }
    var link = composedClosest(el, "a[href]");
    var label = [
      gateInnerText(el),
      getAttr(el, "aria-label"),
      getAttr(el, "title"),
      inputButtonLabel(el),
    ].filter(function (s) { return !!s; }).join(" ").toLowerCase().slice(0, 200);
    var href = (
      (link && getAttr(link, "href")) ||
      getAttr(el, "href") ||
      formSubmitAction(el) ||
      ""
    ).toLowerCase();
    return [label, href, true];
  }

  // Search the current indexed element set, so the model can resolve a target
  // from a description instead of guessing ids out of a stale list. Calls
  // index() first — returned ids are CURRENT. `by` ∈ text (default; substring
  // match on visible text or accessible name), role (exact role/tag/type
  // match), selector (CSS querySelectorAll, cross-referenced with the idMap so
  // matched elements report their current id even after re-renders).
  // Candidates capped at `limit` (default 20, max 20).
  function locateElement(query, opts) {
    index();
    opts = opts || {};
    var q = strOf(query || "").trim();
    var by = strOf(opts.by || "text").toLowerCase();
    var limit = Math.max(1, Math.min(opts.limit || 20, 20));
    var out = [];
    var total = 0;
    if (by === "selector") {
      var matched = [];
      try {
        matched = nativeCall(NAT.arrayFrom, undefined, document.querySelectorAll(q));
      } catch (e) {
        // Invalid CSS selector is an ERROR, never a benign "0 matches" (M39).
        return {
          error: "invalid selector: " + q + " (" + errText(e) + ")",
          count: 0,
          truncated: false,
          candidates: [],
          query: q,
          by: by,
        };
      }
      total = matched.length;
      for (var i = 0; i < matched.length && out.length < limit; i++) {
        var m = matched[i];
        var cid = null;
        mapForEach(idMap, function (el, eid) {
          if (cid === null && el === m) cid = eid;
        });
        // A selector hit can sit outside the global index cap (never indexed)
        // — mint an id so the candidate is reported instead of id:null, while
        // explicitly marking disabled/actionable so selector lookup never
        // launders a dead control as ready to act on.
        if (cid === null) cid = ensureId(m);
        var c = { id: cid, tag: m.tagName.toLowerCase(), role: roleOf(m), name: nameOf(m), text: textOf(m) };
        var tp = m.getAttribute && m.getAttribute("type");
        if (tp) c.type = tp;
        c.disabled = isDisabled(m);
        c.actionable = !c.disabled;
        pushOf(out, c);
      }
      return { count: total, truncated: total > limit, candidates: out, query: q, by: by };
    }
    var ql = q.toLowerCase();
    mapForEach(idMap, function (el, id) {
      var tag = el.tagName.toLowerCase();
      var role = roleOf(el);
      var type = el.getAttribute("type") || "";
      var hit = false;
      if (!q) {
        hit = true;
      } else if (by === "role") {
        hit = role === ql || tag === ql || type === ql;
      } else {
        hit =
          textOf(el).toLowerCase().indexOf(ql) !== -1 ||
          nameOf(el).toLowerCase().indexOf(ql) !== -1;
      }
      if (!hit) return;
      total++;
      if (out.length < limit) {
        var c = { id: id, tag: tag, role: role, name: nameOf(el), text: textOf(el) };
        if (type) c.type = type;
        c.disabled = isDisabled(el);
        c.actionable = !c.disabled;
        pushOf(out, c);
      }
    });
    return { count: total, truncated: total > limit, candidates: out, query: q, by: by };
  }

  // --- find with auto-scroll (v9) ---------------------------------------------
  //
  // locateElement only sees the current index, which prefers viewport-visible
  // elements — a target below the fold is invisible to it. findElement scans
  // like a human: index → look → scroll one viewport → look again, until the
  // page bottom, then one more top-down pass (late lazy-loads), then keep
  // polling until `timeout` for async renders. On a hit the element is scrolled
  // into view and re-indexed so the returned id is immediately actionable.
  function findElement(query, opts) {
    opts = opts || {};
    var by = strOf(opts.by || "text").toLowerCase();
    var timeout = nativeCall(NAT.min, Math, opts.timeout == null ? 10000 : nativeCall(NAT.max, Math, 0, numOf(opts.timeout) || 0), 120000);
    return cancellablePromise(function (resolve) {
      var start = Date.now();
      var wrappedToTop = false;
      var startY = window.scrollY || window.pageYOffset || 0;
      var lastY = -1;
      var timer = null;
      var done = false;
      var doc = document.scrollingElement || document.documentElement;
      function cleanup() {
        if (timer !== null) { try { clearLater(timer); } catch (e) {} timer = null; }
      }
      function finish(result, restoreScroll) {
        if (done) return;
        done = true;
        cleanup();
        if (restoreScroll) {
          try { window.scrollTo(0, startY); } catch (e) { /* detached document */ }
        }
        resolve(result);
      }
      function schedule(ms) {
        timer = later(step, ms);
      }
      function step() {
        if (done) return;
        timer = null;
        var res = locateElement(query, { by: by, limit: 5 });
        if (res.candidates && res.candidates.length) {
          var c = res.candidates[0];
          var el = c.id != null ? mapGet(idMap, strOf(c.id)) : null;
          if (!el && by === "selector") {
            try {
              var m = document.querySelector(query);
              if (m && m.nodeType === 1) {
                c.id = ensureId(m);
                el = m;
              }
            } catch (e) { /* invalid selector already handled by locateElement */ }
          }
          if (el) scrollIntoViewDeep(el);
          finish({ found: true, query: query, by: by, candidate: c, candidates: res.candidates }, false);
          return;
        }
        var maxScroll = nativeCall(NAT.max, Math, 0, doc.scrollHeight - window.innerHeight);
        var y = window.scrollY || window.pageYOffset || 0;
        var timedOut = Date.now() - start >= timeout;
        // Scroll down while the page actually MOVES; stop immediately once
        // cancelled via slot clear / p.cancel() (R-041).
        if (!wrappedToTop && !timedOut && y < maxScroll - 4 && y !== lastY) {
          lastY = y;
          window.scrollBy(0, nativeCall(NAT.round, Math, window.innerHeight * 0.9));
          schedule(350); // let lazy content render
        } else if (!wrappedToTop) {
          wrappedToTop = true;
          window.scrollTo(0, 0);
          schedule(350);
        } else if (!timedOut) {
          schedule(500);
        } else {
          finish({ found: false, query: query, by: by }, true);
        }
      }
      step();
      return function cancelFind() {
        finish({ found: false, query: query, by: by, cancelled: true }, true);
      };
    });
  }

  // --- overlay dismissal (v9) ---------------------------------------------------
  //
  // Cookie banners / newsletter modals / notification popups are the most
  // common obstacle between the agent and the real page. dismissOverlay finds
  // a covering overlay (fixed/absolute, high z-index, large viewport overlap),
  // then clicks its accept/close control. Returns what it matched and clicked.
  var OVERLAY_ACCEPT_RE =
    /^(accept( all)?|agree|i agree|got it|okay|ok|close|dismiss|decline|later|not now|no thanks|continue( browsing)?|reject( all)?|拒绝|不接受|不同意|暂不|以后再说|关闭|知道了|同意|接受|允许|继续浏览|跳过)/i;
  var OVERLAY_ACCEPT_CONTAINS =
    /accept|agree|got it|dismiss|not now|no thanks|reject|拒绝|不同意|暂不|以后再说|知道了|关闭|同意|接受|允许|继续浏览|跳过|只使用必要|necessary only|仅必要/i;

  function overlayCandidates() {
    var vw = window.innerWidth;
    var vh = window.innerHeight;
    var out = [];
    var nodes;
    try {
      nodes = document.querySelectorAll('div, section, aside, dialog, [role="dialog"], [aria-modal="true"]');
    } catch (e) { nodes = []; }
    for (var i = 0; i < nodes.length; i++) {
      var el = nodes[i];
      if (el === document.body || el === document.documentElement) continue;
      if (isEngineNode(el) || (el.id === "xbr-linkage-host")) continue;
      var st;
      try { st = nativeCall(NAT.getComputedStyle, el.ownerDocument.defaultView || window, el); } catch (e) { continue; }
      if (st.position !== "fixed" && st.position !== "absolute") continue;
      var r = el.getBoundingClientRect();
      if (r.width < vw * 0.3 || r.height < 60) continue;
      // Overlap with the viewport must be substantial.
      var ox = Math.min(r.right, vw) - Math.max(r.left, 0);
      var oy = Math.min(r.bottom, vh) - Math.max(r.top, 0);
      if (ox * oy < vw * vh * 0.15) continue;
      // Hidden / transparent / click-through overlays no longer cover the page
      // (fade-out keeps the box in the DOM after it stopped being visible).
      if (!visible(el) || st.pointerEvents === "none") continue;
      // Must actually cover content (the topmost element at its center is
      // inside it, not the page underneath).
      if (typeof document.elementFromPoint === "function") {
        var hit = null;
        var hx = r.left + r.width / 2, hy = r.top + r.height / 2;
        try { hit = elementFromPointDeep(document, hx, hy, 0); } catch (e) {}
        if (hit && hit !== el && !el.contains(hit)) continue;
      }
      var z = parseInt(st.zIndex, 10) || 0;
      var modal = el.getAttribute("aria-modal") === "true" || el.tagName === "DIALOG";
      if (!modal && z < 40) continue;
      pushOf(out, { el: el, zIndex: z, area: r.width * r.height });
    }
    // Deepest/highest first.
    out.sort(function (a, b) { return b.zIndex - a.zIndex || b.area - a.area; });
    return out;
  }

  function overlayCloseButtons(overlay) {
    var btns = [];
    var nodes;
    try {
      nodes = overlay.querySelectorAll('button, a, [role="button"], [aria-label], summary');
    } catch (e) { nodes = []; }
    for (var i = 0; i < nodes.length && btns.length < 8; i++) {
      var el = nodes[i];
      if (isDisabled(el)) continue;
      if (!visible(el)) continue;
      var aria = (el.getAttribute("aria-label") || "").trim();
      var text = (el.innerText || el.value || "").trim();
      if (aria.length > 60 || text.length > 60) continue; // real close buttons are short
      var hay = (aria + " " + text).trim();
      if (
        /close|dismiss|关闭|×|✕|✖|&#/i.test(aria) ||
        OVERLAY_ACCEPT_RE.test(hay) ||
        (hay.length <= 40 && OVERLAY_ACCEPT_CONTAINS.test(hay))
      ) {
        pushOf(btns, el);
      }
    }
    return btns;
  }

  function dismissOverlay() {
    return new NAT.Promise(function (resolve) {
      var clicked = [];
      var okCount = 0;
      var triedBtns = new NAT.Set();
      var started = Date.now();
      var initialOverlays = overlayCandidates();
      var initialCount = initialOverlays.length;
      var result = function (extra) {
        var remaining = overlayCandidates().length;
        // True ONLY when at least one close click really succeeded AND the
        // visible blocking overlays actually decreased (or disappeared).
        var reduced = okCount > 0 && initialCount > 0 && remaining < initialCount;
        var out = {
          dismissed: reduced,
          ok: reduced,
          clicked: clicked,
          remaining: remaining,
          initialCount: initialCount,
          cleared: remaining === 0,
        };
        if (!reduced && initialCount === 0) out.hint = "no visible blocking overlay found";
        if (extra) for (var k in extra) out[k] = extra[k];
        return out;
      };
      function finish(extra) {
        resolve(result(extra));
      }
      function attempt() {
        // Hard stops: too many attempts or time budget exhausted.
        if (clicked.length >= 4 || Date.now() - started > 8000) {
          finish({ hint: "dismiss attempts exhausted — use get_state() and close the overlay manually by element id" });
          return;
        }
        var overlays = overlayCandidates();
        if (!overlays.length) {
          resolve(result(null));
          return;
        }
        // Try an UNTRIED close/accept control, topmost overlay first: clicking
        // the same no-op button 4 times proves nothing and wastes 2.4s.
        var b = null;
        for (var i = 0; i < overlays.length && !b; i++) {
          var btns = overlayCloseButtons(overlays[i].el);
          for (var j = 0; j < btns.length; j++) {
            if (!setHas(triedBtns, btns[j])) { b = btns[j]; break; }
          }
        }
        if (!b) {
          finish({
            hint: "overlay still visible after trying its close controls — use get_state() and inspect it",
          });
          return;
        }
        setAdd(triedBtns, b);
        var desc = (b.getAttribute("aria-label") || b.innerText || b.value || "").trim().slice(0, 40);
        var r = clickEl(b, b.getAttribute(DATA_ATTR) || "");
        var ok = !!(r && r.ok === true);
        if (ok) okCount++;
        pushOf(clicked, { label: desc, ok: ok });
        // Give the overlay time to animate out, then re-check.
        setTimeout(attempt, 600);
      }
      attempt();
    });
  }

  // --- obstacle / anti-bot detection (v9) ------------------------------------
  //
  // CAPTCHAs and bot challenges are the wall the agent most often meets on
  // real sites — and blind-clicking them wastes turns and can worsen the
  // challenge. detectObstacle fingerprints the KNOWN walls (reCAPTCHA /
  // hCaptcha / Cloudflare Turnstile / GeeTest / DataDome / PerimeterX) so
  // get_state can tell the model "this needs a human", instead of letting it
  // guess.
  var OBSTACLE_SIGS = [
    { type: "recaptcha", re: /recaptcha|google\.com\/recaptcha/i },
    { type: "hcaptcha", re: /hcaptcha\.com/i },
    // Require an actual Cloudflare Turnstile widget/script endpoint — the bare
    // word "turnstile" matched ordinary tech articles explaining it.
    { type: "cloudflare-turnstile", re: /challenges\.cloudflare\.com|cf-turnstile|turnstile\.min\.js/i },
    { type: "geetest", re: /geetest\.com/i },
    { type: "datadome", re: /datadome|cts\.ddrsp\.com/i },
    { type: "perimeterx", re: /perimeterx|px-cdn|pxchk/i },
    { type: "arkose", re: /arkoselabs|funcaptcha/i },
  ];
  var CHALLENGE_TEXT_RE =
    /unusual traffic|verify you are human|are you a robot|确认您是真人|安全验证|人机验证|异常流量|请完成验证/i;

  // getStateInner caches detectObstacle() here; see the call site for why.
  var obstacleCache = { time: 0, version: -1, result: { blocked: false, needsHuman: false, obstacles: [] } };

  function detectObstacle() {
    var obstacles = [];
    var seen = newDict();
    // Same-origin iframes are inspectable directly; cross-origin ones leak
    // their src attribute — the fingerprint lives in the URL either way.
    forEachSameOriginFrame(document, function (doc) {
      var frames = doc.querySelectorAll("iframe[src]");
      for (var i = 0; i < frames.length; i++) {
        var src = frames[i].getAttribute("src") || "";
        for (var j = 0; j < OBSTACLE_SIGS.length; j++) {
          if (!seen[OBSTACLE_SIGS[j].type] && OBSTACLE_SIGS[j].re.test(src)) {
            seen[OBSTACLE_SIGS[j].type] = true;
            pushOf(obstacles, { type: OBSTACLE_SIGS[j].type, source: "iframe", detail: src.slice(0, 120) });
          }
        }
      }
    });
    // Script tags (turnstile/dGeetest can load widgetless scripts).
    var scripts = document.querySelectorAll("script[src]");
    for (var i = 0; i < scripts.length; i++) {
      var s = scripts[i].getAttribute("src") || "";
      for (var j = 0; j < OBSTACLE_SIGS.length; j++) {
        if (!seen[OBSTACLE_SIGS[j].type] && OBSTACLE_SIGS[j].re.test(s)) {
          seen[OBSTACLE_SIGS[j].type] = true;
          pushOf(obstacles, { type: OBSTACLE_SIGS[j].type, source: "script", detail: s.slice(0, 120) });
        }
      }
    }
    // Full-page challenge interstitials (Cloudflare "checking your browser").
    var bodyText = (document.body && document.body.innerText ? document.body.innerText : "").slice(0, 3000);
    if (CHALLENGE_TEXT_RE.test(bodyText)) {
      pushOf(obstacles, { type: "challenge-text", source: "text" });
    }
    return { blocked: obstacles.length > 0, needsHuman: obstacles.length > 0, obstacles: obstacles };
  }

  // --- intent primitives (v9) --------------------------------------------------
  //
  // High-frequency compound intents as one tool call: the model says WHAT it
  // wants ("search for X") and the bridge executes the whole procedure
  // (locate the search box → click/focus → type → Enter → wait for results)
  // with the same self-heal logic the individual actions use. Saves 4-8
  // turns per intent and removes a whole class of element-guessing mistakes.
  // Private helpers immediately around `intentSearch` — keep selector order,
  // visibility and disabled rules in sync with Rust `SUBMIT_CONTEXT_SCRIPT`
  // (probe.rs, R-058) so pre-submit context and actual submission pick the box.
  function intentSearchInDisabledFieldset(el) {
    var p = el && el.parentElement;
    while (p) {
      if (p.tagName === "FIELDSET" && (p.disabled || attrValue(p, "disabled") !== null)) {
        // HTML spec: descendants of the disabled fieldset's FIRST <legend>
        // child remain enabled; `:disabled` also exempts them.
        var firstLegend = null;
        for (var c = p.firstElementChild; c; c = c.nextElementSibling) {
          if (c.tagName === "LEGEND") { firstLegend = c; break; }
        }
        var inLegend = false;
        for (var a = el.parentElement; a && a !== p; a = a.parentElement) {
          if (a === firstLegend) { inLegend = true; break; }
        }
        if (!inLegend) return true;
      }
      p = p.parentElement;
    }
    return false;
  }

  function intentSearchFindBox() {
    // Search box heuristics, strongest signal first.
    var sels = [
      'input[type="search"]',
      '[role="searchbox"]',
      'form[role="search"] input:not([type="hidden"])',
      'input[name*="search" i]',
      'input[id*="search" i]',
      'input[placeholder*="search" i]',
      'input[aria-label*="search" i]',
      'input[placeholder*="搜索" i]',
      'input[aria-label*="搜索" i]',
    ];
    var box = null;
    for (var i = 0; i < sels.length && !box; i++) {
      var nodes;
      try { nodes = document.querySelectorAll(sels[i]); } catch (e) { continue; }
      for (var j = 0; j < nodes.length; j++) {
        if (visible(nodes[j]) && !isDisabled(nodes[j]) && !intentSearchInDisabledFieldset(nodes[j])) {
          box = nodes[j];
          break;
        }
      }
    }
    return box;
  }

  function intentSearchSubmitInfo(box, query) {
    var form = box && box.form ? box.form : null;
    var action = "";
    var method = "get";
    if (form) {
      // `form.action` IDL already resolves `action` against `document.baseURI`
      // (so <base href> works) and handles missing/empty action attributes.
      try { action = String(form.action || ""); } catch (e) {}
      try { method = String(form.method || "get").toLowerCase(); } catch (e2) { method = "get"; }
    } else {
      try { action = String(location.href); } catch (e3) {}
    }
    var name = "";
    try { name = String(box.getAttribute("name") || ""); } catch (e4) {}
    return {
      boxId: box && box.id ? String(box.id) : "",
      formAction: action,
      method: method,
      queryName: name,
      queryValue: box && box.value != null ? strOf(box.value) : strOf(query),
    };
  }

  function intentSearch(query) {
    return new NAT.Promise(function (resolve) {
      var q = strOf(query == null ? "" : query);
      if (!q.trim()) {
        resolve({ ok: false, error: "empty query" });
        return;
      }
      var box = intentSearchFindBox();
      if (!box) {
        resolve({ ok: false, error: "no search box found — use get_state/locate_element and fill manually" });
        return;
      }
      scrollIntoViewDeep(box);
      var label = labelOf(box) || (box.getAttribute("placeholder") || "").slice(0, 40);
      var r = fill(elIndexOf(box), q);
      if (!r || r.ok !== true) {
        resolve({ ok: false, error: "fill failed: " + (r && r.error), box: label });
        return;
      }
      var submitInfo = intentSearchSubmitInfo(box, q);
      // Host-readable snapshot of the REAL chosen box + browser IDL action/method
      // (also returned on settled results); never stored on frozen `__xbr`.
      try { window.__xbrLastIntentSearchSubmit = submitInfo; } catch (e0) {}
      var urlBefore = location.href;
      setTimeout(function () {
        lastActionUrl = location.href;
        var key = pressKey("enter");
        submitPlainForm(box, key, urlBefore);
        // Wait for results: settle on network idle, bounded.
        nativeCall(NAT.then, waitForNetworkIdle(8000, 700), function (w) {
          resolve({
            ok: true,
            box: label,
            url: location.href,
            formAction: submitInfo.formAction,
            method: submitInfo.method,
            boxId: submitInfo.boxId,
            networkIdle: !!(w && w.idle),
          });
        }, function () {
          resolve({
            ok: true,
            box: label,
            url: location.href,
            formAction: submitInfo.formAction,
            method: submitInfo.method,
            boxId: submitInfo.boxId,
            networkIdle: false,
          });
        });
      }, 150);
    });
  }

  // A synthetic Enter (see `pressKey`) runs only what the page LISTENS for. A
  // browser submits the form as the key's DEFAULT action ("implicit
  // submission"), so a plain HTML form with no script on it never moved — the
  // intent reported success on a page that had not searched. Such a form is
  // submitted natively instead, unless anything shows the page handled the
  // key itself:
  //   - the key event was default-prevented by a page handler;
  //   - the box or its form carries framework wiring (see `frameworkWired`) —
  //     component code handles Enter without necessarily calling
  //     preventDefault, and a native submit would tear the app down;
  //   - the URL already moved (a router took it);
  //   - the page reacted at all in the meantime: a handler that ran almost
  //     always changes SOMETHING in the DOM (results, a spinner, a closed
  //     suggestion list). No page script, on the other hand, leaves the
  //     document perfectly still — which is the only form this may submit.
  // `requestSubmit` raises a real `submit` event first, so a page that
  // handles `submit` and prevents its default keeps control either way.
  function submitPlainForm(box, key, urlBefore) {
    var form = box.form;
    if (!form || typeof form.requestSubmit !== "function") return;
    if (key.defaultPrevented || frameworkWired(box, form)) return;
    var reacted = false;
    if (typeof NAT.MutationObserver !== "function") return;
    var observer = new NAT.MutationObserver(function () { reacted = true; });
    observer.observe(document.documentElement, {
      childList: true,
      subtree: true,
      attributes: true,
      characterData: true,
    });
    setTimeout(function () {
      observer.disconnect();
      // A router that handled the key has moved the URL by now; a page that
      // navigated away took this callback with it.
      if (reacted || location.href !== urlBefore || !form.isConnected || !box.isConnected) {
        return;
      }
      try {
        form.requestSubmit();
      } catch (e) {
        /* invalid form or unsupported — nothing further to try */
      }
    }, 400);
  }

  // Whether a component framework manages the search box or its form. Those
  // tag the DOM nodes they own with non-standard own properties; inline
  // handler attributes (`onkeydown` / `onsubmit`) count as wiring too.
  var FRAMEWORK_MARKS = /^__(react|vue|ng|svelte)/i;
  function frameworkWired(box, form) {
    for (var el = box; el; el = el.parentElement) {
      var keys = Object.keys(el);
      for (var i = 0; i < keys.length; i++) {
        if (FRAMEWORK_MARKS.test(keys[i])) return true;
      }
      if (el === form) break;
    }
    return !!(
      box.onkeydown ||
      box.onkeypress ||
      form.onsubmit ||
      form.onkeydown
    );
  }

  // Current xb id for an element (assigns one if it isn't indexed yet).
  function elIndexOf(el) {
    return ensureId(el);
  }

  // --- element highlighting (v8) -------------------------------------------
  // Visual feedback for the agent's next action: a green outline + numbered
  // badge, same style as the screenshot annotations (#00E676 box, #212134
  // badge) so what the user sees on the page matches what the model sees in
  // its annotated screenshot. The outline lives on the elements themselves
  // (it survives scrolls/reflows for free); the badge is a fixed-position div
  // tracked on scroll/resize. Elements inside same-origin iframes draw into
  // their own frame document — fixed positioning + the frame-local rect stay
  // consistent there, and the badge rides along when the top page scrolls.
  var hlElements = new NAT.Set(); // currently highlighted elements
  // Previous inline outline styles, restored on clear — resetting to ""
  // destroyed a site's own inline outline declarations.
  var hlPrevStyles = new NAT.Map();
  // Style attribute values written by clearHighlights(); the MutationObserver
  // runs later (microtask) after hlElements was already cleared, so it checks
  // this map to keep treating the engine's own outline restore as a page change.
  var hlClearedStyles = new NAT.WeakMap();
  var hlBadge = null; // current badge element
  var hlBadgeDoc = null; // document that owns the badge
  var hlBadgeEl = null; // highlighted element the badge anchors to
  var hlOnScroll = null; // scroll/resize listeners

  function highlightElement(id) {
    var el = byId(id);
    if (!el) {
      return {
        ok: false,
        error:
          "element " + id + " not found (page updated; call getState() for fresh ids)",
      };
    }
    setAdd(hlElements, el);
    if (!mapHas(hlPrevStyles, el)) {
      mapSet(hlPrevStyles, el, {
        outline: el.style.outline,
        outlineOffset: el.style.outlineOffset,
      });
    }
    el.style.outline = "2px solid #00E676";
    el.style.outlineOffset = "2px";
    if (!hlBadge) {
      // One numbered badge for the primary target (the first highlight). Marked
      // so the change tracker (v8) can ignore the badge's own DOM churn.
      var doc = el.ownerDocument;
      var badge = doc.createElement("div");
      badge.setAttribute("data-xb-hl", "1");
      badge.textContent = strOf(id);
      badge.style.cssText =
        "position:fixed;z-index:2147483647;background:#212134;color:#fff;" +
        "font:bold 12px/1 system-ui,sans-serif;padding:2px 6px;border-radius:3px;" +
        "border:1px solid #00E676;box-shadow:0 1px 3px rgba(0,0,0,.5);" +
        "pointer-events:none;";
      (doc.body || doc.documentElement).appendChild(badge);
      hlBadge = badge;
      hlBadgeDoc = doc;
      hlBadgeEl = el;
      positionBadge();
      hlOnScroll = positionBadge;
      var win = doc.defaultView;
      win.addEventListener("scroll", hlOnScroll, true);
      win.addEventListener("resize", hlOnScroll);
    }
    return { ok: true, id: strOf(id) };
  }

  function positionBadge() {
    if (!hlBadge || !hlBadgeEl || !hlBadgeEl.isConnected) return;
    var r = hlBadgeEl.getBoundingClientRect();
    var left = Math.max(0, r.left);
    var top = r.top - hlBadge.offsetHeight - 2;
    if (top < 0) top = r.top + 2; // element at the very top: badge below it
    hlBadge.style.left = left + "px";
    hlBadge.style.top = Math.max(0, top) + "px";
  }

  function clearHighlights() {
    setForEach(hlElements, function (el) {
      // Restore the element's OWN inline styles instead of blanking them —
      // "" destroyed sites that styled targets via inline outline rules.
      if (el.isConnected) {
        var prev = mapGet(hlPrevStyles, el);
        el.style.outline = prev ? prev.outline : "";
        el.style.outlineOffset = prev ? prev.outlineOffset : "";
        weakSet(hlClearedStyles, el, el.getAttribute("style") || "");
      }
    });
    setClear(hlElements);
    mapClear(hlPrevStyles);
    if (hlOnScroll && hlBadgeDoc) {
      var win = hlBadgeDoc.defaultView;
      win.removeEventListener("scroll", hlOnScroll, true);
      win.removeEventListener("resize", hlOnScroll);
    }
    if (hlBadge && hlBadge.parentNode) {
      hlBadge.parentNode.removeChild(hlBadge);
    }
    hlBadge = null;
    hlBadgeDoc = null;
    hlBadgeEl = null;
    hlOnScroll = null;
  }

  // --- DOM change tracking (v8) --------------------------------------------
  // A long-lived, cheap MutationObserver that only counts mutations between
  // getState() calls. getState() reports the delta since the previous call so
  // the agent can tell whether its click/fill actually changed the page —
  // without the observer doing any heavy per-mutation work (counters only,
  // plus the tag of the first added node for a one-line summary).
  var changeObs = null;
  var changeCounts = { added: 0, removed: 0, attr: 0, first: "", url: "", title: "" };
  // Monotonic page-change counter (v9): every real (non-engine) mutation bumps
  // it. Unlike changeCounts it never resets, so it can gate cheap caches that
  // must know "did the DOM change since I last looked" — e.g. detectObstacle.
  var domVersion = 0;
  // v9 element-level diff detail (capped lists): actionable added elements,
  // removed elements (with their last id/name), and attr/text changes keyed by
  // xb id — so the model sees WHAT changed, not just how much.
  var DETAIL_CAP = 20;
  var changeDetail = { added: [], removed: [], changed: [] };

  function isActionableEl(el) {
    if (!el || el.nodeType !== 1 || !el.matches) return false;
    try { return el.matches(ACTIONABLE); } catch (e) { return false; }
  }

  // Compact element brief for the diff lists: current xb id (if indexed),
  // tag, role and a short label.
  function elBrief(el) {
    var id = null;
    try { id = el.getAttribute(DATA_ATTR); } catch (e) {}
    var b = {
      tag: el.tagName ? el.tagName.toLowerCase() : "#node",
      name: (typeof el.getAttribute === "function" ? el.getAttribute("aria-label") : "") || "",
      text: textOf(el),
    };
    if (id) b.id = id;
    return b;
  }

  function installChangeTracker() {
    if (changeObs || typeof NAT.MutationObserver !== "function") return;
    // Baseline URL/title at install time so the first getState() doesn't
    // report a spurious urlChanged/titleChanged.
    changeCounts = { added: 0, removed: 0, attr: 0, first: "", url: location.href, title: document.title };
    changeDetail = { added: [], removed: [], changed: [] };
    changeObs = new NAT.MutationObserver(function (mutations) {
      for (var i = 0; i < mutations.length; i++) {
        var m = mutations[i];
        // Skip the engine's own bookkeeping: data-xb-id rewrites from index()
        // and the highlight badge (data-xb-hl) must not look like page changes.
        // The filters below MUST run before domVersion/changeCounts are
        // touched — index() removes+re-sets data-xb-id on every element each
        // getState, and highlight writes/clears style.outline; counting those
        // self-inflicted mutations would bump domVersion every round and make
        // the detectObstacle cache gate always miss.
        if (isEngineNode(m.target)) continue;
        if (m.type === "attributes") {
          if (m.attributeName === DATA_ATTR) continue;
          // The highlight outline rewrites `style` on live elements — ignore
          // that too (both while highlighted and the cleanup write, which the
          // observer only sees after hlElements was cleared).
          if (m.attributeName === "style") {
            if (setHas(hlElements, m.target)) continue;
            var clearedStyle = weakGet(hlClearedStyles, m.target);
            if (clearedStyle !== undefined) {
              if ((m.target.getAttribute("style") || "") === clearedStyle) continue;
              weakDelete(hlClearedStyles, m.target);
            }
          }
          // A framework re-writing the SAME value (class churn from CSS
          // animations, spinner styles, virtual-list inline styles) is not a
          // page change. Counting it advanced domVersion every frame, so
          // clickProbe always answered "DOM changed" — the engine never
          // escalated a synthetic click to a real one — and the detectObstacle
          // cache never hit.
          if (m.oldValue !== null && m.oldValue === m.target.getAttribute(m.attributeName)) continue;
          domVersion++;
          changeCounts.attr++;
          if (changeDetail.changed.length < DETAIL_CAP && m.target.nodeType === 1) {
            var cb = elBrief(m.target);
            var nv = m.target.getAttribute(m.attributeName);
            if (nv && nv.length > 40) nv = nv.slice(0, 37) + "...";
            pushOf(changeDetail.changed, {
              id: cb.id || null, tag: cb.tag, attr: m.attributeName, value: nv,
            });
          }
        } else if (m.type === "characterData") {
          domVersion++;
          if (changeDetail.changed.length < DETAIL_CAP && m.target && m.target.parentElement) {
            var pb = elBrief(m.target.parentElement);
            pushOf(changeDetail.changed, {
              id: pb.id || null, tag: pb.tag, attr: "text",
              value: short(strOf(m.target.nodeValue || "")),
            });
          }
        } else if (m.type === "childList") {
          var real = false;
          if (m.addedNodes && m.addedNodes.length) {
            for (var k = 0; k < m.addedNodes.length; k++) {
              if (isEngineNode(m.addedNodes[k])) continue;
              real = true;
              changeCounts.added++;
              if (!changeCounts.first) changeCounts.first = nodeBrief(m.addedNodes[k]);
              var an = m.addedNodes[k];
              if (an.nodeType === 1) observeShadowRoots(an);
              if (changeDetail.added.length < DETAIL_CAP && isActionableEl(an) && visible(an)) {
                pushOf(changeDetail.added, elBrief(an));
              }
            }
          }
          if (m.removedNodes && m.removedNodes.length) {
            for (var k2 = 0; k2 < m.removedNodes.length; k2++) {
              if (isEngineNode(m.removedNodes[k2])) continue;
              real = true;
              changeCounts.removed++;
              var rn = m.removedNodes[k2];
              if (changeDetail.removed.length < DETAIL_CAP && isActionableEl(rn)) {
                pushOf(changeDetail.removed, elBrief(rn));
              }
            }
          }
          if (real) domVersion++;
        }
      }
    });
    changeObs.observe(document.documentElement, CHANGE_OBS_OPTS);
    // A MutationObserver never sees inside a shadow root: on a shadow-DOM app
    // domVersion stayed put, so every click probe reported "no DOM change" and
    // the engine escalated to a REAL OS click each time (and getState's change
    // counters stayed at 0). Observe every open shadow root as well.
    observeShadowRoots(document.documentElement);
  }

  var CHANGE_OBS_OPTS = {
    childList: true,
    subtree: true,
    attributes: true,
    attributeOldValue: true,
    characterData: true,
    characterDataOldValue: false,
  };

  function observeShadowRoots(node, targetObs) {
    var obs = targetObs || changeObs;
    if (!obs || !node || !node.querySelectorAll) return;
    var hosts = node.querySelectorAll("*");
    for (var i = 0; i < hosts.length; i++) {
      var sr = hosts[i].shadowRoot;
      if (sr) {
        try { obs.observe(sr, CHANGE_OBS_OPTS); } catch (e) {}
        observeShadowRoots(sr, obs);
      }
    }
    if (node.shadowRoot) {
      try { obs.observe(node.shadowRoot, CHANGE_OBS_OPTS); } catch (e) {}
      observeShadowRoots(node.shadowRoot, obs);
    }
  }

  // True for nodes the engine itself creates or mutates (highlight badge,
  // find-in-page marks, and element-attribute rewrites during index()). These
  // are excluded from the change summary so the agent only sees real page
  // changes — Ctrl+F marks used to be reported as page mutations (and could
  // confuse frameworks watching the DOM).
  function isEngineNode(n) {
    return (
      n &&
      n.nodeType === 1 &&
      ((n.getAttribute && n.getAttribute("data-xb-hl") !== null) ||
        n.tagName === "XB-FIND-MARK")
    );
  }

  function nodeBrief(n) {
    if (n.nodeType === 1) {
      var t = n.tagName.toLowerCase();
      if (n.id) t += "#" + n.id;
      return t;
    }
    return "#text";
  }

  function uninstallChangeTracker() {
    if (!changeObs) return;
    changeObs.disconnect();
    changeObs = null;
  }

  // Delta since the previous getState(); resets the counters. `tracking:false`
  // when automation mode is off (tracker only runs during agent sessions).
  function takeChanges() {
    if (!changeObs) {
      return {
        added: 0,
        removed: 0,
        attr: 0,
        urlChanged: false,
        titleChanged: false,
        first: "",
        tracking: false,
      };
    }
    var c = changeCounts;
    var out = {
      added: c.added,
      removed: c.removed,
      attr: c.attr,
      urlChanged: c.url !== location.href,
      titleChanged: c.title !== document.title,
      first: c.first,
      tracking: true,
    };
    // Element-level detail (v9): actionable elements that appeared/vanished
    // and attr/text changes, each capped. `changed` may include null-id
    // entries for elements not in the current index.
    if (changeDetail.added.length) out.addedElements = changeDetail.added;
    if (changeDetail.removed.length) out.removedElements = changeDetail.removed;
    if (changeDetail.changed.length) out.changedElements = changeDetail.changed;
    changeCounts = { added: 0, removed: 0, attr: 0, first: "", url: location.href, title: document.title };
    changeDetail = { added: [], removed: [], changed: [] };
    return out;
  }

  // The topmost element at (x, y) of a document, descending into OPEN shadow
  // roots. `elementFromPoint` never answers with a node inside a shadow tree —
  // it returns the shadow HOST instead — so for a target in a component's
  // shadow tree the raw hit is always its own host. The two live in different
  // trees and neither `contains` the other, which made every component-library
  // button look "covered" and unclickable. Closed roots stay opaque to this
  // script (and nothing inside them is ever indexed).
  function deepElementFromPoint(doc, x, y) {
    var hit = pointInDoc(doc, x, y);
    // Bounded walk: each step enters the root of the element it just hit.
    for (var i = 0; hit && hit.shadowRoot && i < 32; i++) {
      var inner = shadowPointIn(hit.shadowRoot, x, y);
      if (!inner || inner === hit) break;
      hit = inner;
    }
    return hit;
  }

  // The topmost element at the target's center — used to detect occlusion by
  // cookie banners / modal overlays that would swallow a real click.
  // elementFromPoint is per-document: for a same-origin iframe target we also
  // map the point up through every ancestor frame (adding frame box + border)
  // and hit-test each ancestor document (R-040). Continuing past a level only
  // happens when that ancestor's hit IS the iframe container (or inside it).
  function topAtCenter(el) {
    var r = el.getBoundingClientRect();
    if (r.width === 0 || r.height === 0) return null;
    var doc = el.ownerDocument;
    var lx = r.left + r.width / 2;
    var ly = r.top + r.height / 2;
    var localHit = null;
    try { localHit = deepElementFromPoint(doc, lx, ly); } catch (e) { localHit = null; }
    var px = lx;
    var py = ly;
    var win = null;
    try { win = (doc && doc.defaultView) || null; } catch (e) { win = null; }
    var guard = 0;
    while (win && guard++ < 16) {
      var fr = null;
      try { fr = win.frameElement || null; } catch (e) { fr = null; }
      if (!fr) break;
      var frRect = fr.getBoundingClientRect();
      px += frRect.left + (fr.clientLeft || 0);
      py += frRect.top + (fr.clientTop || 0);
      var parentDoc = fr.ownerDocument;
      var parentWin = null;
      try { parentWin = (parentDoc && parentDoc.defaultView) || null; } catch (e) { parentWin = null; }
      var outerHit = null;
      if (parentDoc) {
        try { outerHit = deepElementFromPoint(parentDoc, px, py); } catch (e) { outerHit = null; }
      }
      // A modal/overlay in an outer document intercepted the point above the
      // iframe: report THAT node as covering the inner target. `outerHit === fr`
      // (or a node inside the iframe container) means the outer path is clear.
      if (outerHit && outerHit !== fr && !composedContains(fr, outerHit)) {
        return outerHit;
      }
      win = parentWin;
    }
    return localHit;
  }

  // Whether `el` lives inside a shadow tree that `host` hosts — directly, or
  // through further nested hosts.
  function insideShadowOf(el, host) {
    for (var node = el; node; ) {
      var root = null;
      try {
        root = NAT.getRootNode ? nativeCall(NAT.getRootNode, node) : node.getRootNode();
      } catch (e) { root = null; }
      // A plain Document has no host: the walk ended without a match.
      if (!root || !root.host) return false;
      if (root.host === host) return true;
      node = root.host;
    }
    return false;
  }

  // Pre-click sanity: disabled controls and elements covered by an overlay.
  // Returns {ok:true} or {ok:false, error}.
  function checkInteractable(el, id) {
    if (isDisabled(el)) {
      return { ok: false, error: "element " + id + " is disabled" };
    }
    var top = topAtCenter(el);
    // Shadow hits may stop at `el`'s own host (`insideShadowOf`); `top` inside
    // `el` (light or shadow tree) is also unoccluded.
    if (top && top !== el && !composedContains(el, top) && !insideShadowOf(el, top)) {
      var t = (top.innerText || attrValue(top, "aria-label") || top.tagName || "").trim();
      if (t.length > 40) t = t.slice(0, 37) + "...";
      return { ok: false, error: "element " + id + " is covered by " + t };
    }
    return { ok: true };
  }

  // Scroll the element into view in its own frame, then pull each ancestor
  // frame into view of the top viewport (an iframe can sit below the fold even
  // when its inner element is already perfectly scrolled).
  function scrollIntoViewDeep(el) {
    try { el.scrollIntoView({ block: "center", behavior: "instant" }); } catch (e) {}
    var fr = el.ownerDocument.defaultView.frameElement;
    while (fr) {
      try { fr.scrollIntoView({ block: "center", behavior: "instant" }); } catch (e) {}
      fr = fr.ownerDocument.defaultView.frameElement;
    }
  }

  // Dispatch one mouse/pointer event at the element center. Many component
  // libraries (and anti-bot checks) listen for the full sequence rather than
  // just `click`, so click() fires the whole real-browser order: pointerdown →
  // mousedown → focus → pointerup → mouseup → click.
  function fireMouse(el, type, detail, buttons) {
    var r = nativeRect(el);
    var opts = {
      bubbles: true,
      cancelable: true,
      composed: true,
      // clientX/Y are frame-local; nested iframes get correct coords because
      // the event is dispatched on the element inside its own document.
      clientX: r.left + r.width / 2,
      clientY: r.top + r.height / 2,
      button: 0,
      buttons: buttons,
      detail: detail,
      view: el.ownerDocument.defaultView,
    };
    if (type.indexOf("pointer") === 0) {
      if (!NAT.PointerEvent) return;
      opts.pointerId = 1;
      opts.isPrimary = true;
      opts.pointerType = "mouse";
      try { el.dispatchEvent(new NAT.PointerEvent(type, opts)); } catch (e) {}
    } else {
      try { el.dispatchEvent(new NAT.MouseEvent(type, opts)); } catch (e) {}
    }
  }

  // Core click on a resolved element (shared by click() and dismissOverlay()).
  function clickEl(el, id) {
    // Instant scroll: a smooth scroll would keep shifting the page while the
    // click fires, leaving the target half-scrolled and coordinates stale.
    scrollIntoViewDeep(el);
    var check = checkInteractable(el, id);
    if (!check.ok) return check;
    // Snapshot URL/DOM/native state so the probe can detect navigation,
    // DOM changes and state toggles (see captureActionBaseline).
    captureActionBaseline(el, id);
    // Full event sequence (real browsers focus on mousedown). The final
    // native el.click() keeps default actions (link navigation, form submit)
    // which bare dispatchEvent does not trigger.
    fireMouse(el, "pointerdown", 1, 1);
    fireMouse(el, "mousedown", 1, 1);
    if (el.focus && el.ownerDocument.activeElement !== el) {
      try { el.focus({ preventScroll: true }); } catch (e) {}
    }
    fireMouse(el, "pointerup", 1, 0);
    fireMouse(el, "mouseup", 1, 0);
    try { el.click(); } catch (e) {
      fireMouse(el, "click", 1, 0);
    }
    return { ok: true };
  }

  function click(id) {
    var el = byId(id);
    if (!el) return notFound(id);
    return clickEl(el, id);
  }

  // Effect probe: the engine calls this ~300ms after a successful click to
  // report what observably changed so the model can tell the click actually
  // took effect instead of blindly re-clicking. Kept synchronous on purpose —
  // eval_with_callback doesn't await promises, so the probe is a separate eval
  // the engine schedules.
  //
  // Note: `focused` is reported but is NOT an effect signal (see the
  // lastActionUrl/captureActionBaseline comment) — the synthetic click focuses
  // the target itself. Effects are urlChanged / targetGone / domChanged /
  // stateChanged, which the engine's escalation uses to decide on a REAL
  // OS-level click retry.
  // DOM mutations observed during a baseline window are of two kinds:
  // `targetDomChanged` (target subtree + shallow sibling counter/menu branch,
  // excluding body/html/ancestor-container churn and other controls) and
  // window-level `domChanged` (broader page signal). Rust escalates to real
  // input only when targetDomChanged/state/url/targetGone are all false.
  function entryDomChanged(entry) {
    if (!entry) return false;
    return entry.mutations > 0 ||
      (entry.fallbackDom && !!changeObs && domVersion !== entry.dom);
  }

  function stateDiffers(el, st) {
    if (!el || !st) return false;
    var curExpanded = attrValue(el, "aria-expanded");
    return (
      (st.checked !== undefined && el.checked !== st.checked) ||
      (st.selectedIndex !== undefined && el.selectedIndex !== st.selectedIndex) ||
      (st.value !== undefined && el.value !== st.value) ||
      (st.open !== undefined && el.open !== st.open) ||
      (curExpanded !== st.expanded)
    );
  }

  function clickProbe(id) {
    var entry = mapGet(actionBaselines, actionProbeKey(null, id));
    var el = entry ? entry.el : mapGet(idMap, strOf(id));
    // Focus lives in the element's own frame document (activeElement is
    // frame-local), so compare there for iframe targets.
    return {
      urlChanged: entry ? location.href !== entry.url : false,
      targetGone: !el || !el.isConnected,
      domChanged: entryDomChanged(entry),
      // Target/sibling-attributable DOM signal; `domChanged` is window-scoped
      // for unattributable popups/toasts and is a weaker signal for Rust.
      targetDomChanged: !!(entry && entry.targetMutations > 0),
      tracked: entry ? (entry.tracked || !!changeObs) : !!changeObs,
      stateChanged: !!(el && entry && stateDiffers(el, entry.state)),
      focused: isElementFocused(el),
    };
  }

  // Generic effect probe for non-click actions: the engine calls this ~300ms
  // after fill/select/scroll/hover/… and merges the result into the action's
  // tool result, so the model sees whether the action observably took effect
  // (and, for fill, whether a framework rolled the value back).
  function actionProbe(kind, id, value) {
    var el = id != null && id !== "" ? mapGet(idMap, strOf(id)) : null;
    var urlChanged = location.href !== lastActionUrl;
    var targetGone = id != null && id !== "" && (!el || !el.isConnected);
    var out = {
      urlChanged: urlChanged,
      targetGone: targetGone,
      focused: id != null && id !== "" && isElementFocused(el),
    };
    if (kind === "fill" && el) {
      var isCE = isContentEditableEl(el);
      if (isCE || el.value !== undefined) {
        var curVal = isCE ? ceTextOf(el) : strOf(el.value);
        var expected = value == null ? "" : strOf(value);
        out.valueMatched = curVal === expected;
        // Always refresh valueNow on every probe: a rich-text framework
        // (ProseMirror/Lexical) rolling the DOM back asynchronously must not
        // leave the model reading the t=0 value from fill().
        if (!isPassword(el)) out.valueNow = short(curVal);
      }
    }
    if (kind === "type" && el) {
      // Insert semantics: the value `typeText` should have produced for THIS
      // action (recorded when it ran), not the typed text on its own.
      var ceTyping = isContentEditableEl(el);
      if ((ceTyping || el.value !== undefined) && lastTypeAction && lastTypeAction.id === strOf(id)) {
        var typedNow = ceTyping ? ceTextOf(el) : strOf(el.value);
        if (lastTypeAction.expected !== null) {
          out.valueMatched = typedNow === lastTypeAction.expected;
        }
        if (!isPassword(el)) out.valueNow = short(typedNow);
      }
    }
    if (kind === "select" && el && el.tagName === "SELECT") {
      var selOpt = el.selectedIndex >= 0 ? el.options[el.selectedIndex] : null;
      out.selectedIndex = el.selectedIndex;
      out.selected = selOpt ? selOpt.value : el.value;
      // Re-check against the option/value selected at action time: catches
      // frameworks rolling the selection back asynchronously after change.
      if (lastSelectAction && lastSelectAction.id === strOf(id)) {
        // Same rule as `selectOption`: the option node itself, or the option
        // now carrying the requested value after a list re-render.
        out.selectedMatched = !!selOpt && (selOpt === lastSelectAction.opt ||
          strOf(selOpt.value) === strOf(lastSelectAction.value));
        out.valueMatched = !!selOpt && strOf(selOpt.value) === strOf(lastSelectAction.value);
      }
    }
    if (kind === "drag") {
      var dragEntry = id != null && id !== "" ? mapGet(actionBaselines, actionProbeKey(null, id)) : null;
      var domChanged = entryDomChanged(dragEntry);
      var st = dragEntry && dragEntry.state;
      var stateChanged = !!(el && st && stateDiffers(el, st));
      var posChanged = false;
      var baseRect = (dragEntry && dragEntry.dragRect) || lastDragRect;
      if (el && baseRect) {
        var vrNow = viewportRectOf(el);
        posChanged = nativeCall(NAT.abs, Math, vrNow.left - baseRect.left) > 1 ||
          nativeCall(NAT.abs, Math, vrNow.top - baseRect.top) > 1;
      }
      out.positionChanged = posChanged;
      out.domChanged = domChanged;
      out.targetDomChanged = !!(dragEntry && dragEntry.targetMutations > 0);
      out.stateChanged = stateChanged;
      out.tracked = dragEntry ? (dragEntry.tracked || !!changeObs) : !!changeObs;
      out.verified = urlChanged || targetGone || domChanged || stateChanged || posChanged;
    }
    if (kind === "scroll") {
      out.scrollY = (document.scrollingElement || document.documentElement).scrollTop;
    }
    return out;
  }

  // Element center in TOP-document VIEWPORT coordinates (frame boxes stacked,
  // NO scroll offsets — viewportRectOf math) for the engine's real-input
  // fallback when a synthetic click has no observable effect. The engine
  // converts with viewport_to_screen (no top-scroll subtraction); using page
  // coordinates here would double-count the top scroll, and the OLD pageRectOf
  // version added each inner frame's own scroll too, shifting real clicks by
  // that amount for targets inside scrolled same-origin iframes.
  function elementCenter(id) {
    var el = byId(id);
    if (!el) return { ok: false };
    var vr = viewportRectOf(el);
    return {
      ok: true,
      x: nativeCall(NAT.round, Math, vr.left + vr.width / 2),
      y: nativeCall(NAT.round, Math, vr.top + vr.height / 2),
    };
  }

  function nonTextFillError(el, id, action) {
    var t = el.tagName === "INPUT" ? strOf(el.type || "text").toLowerCase() : "";
    if (t === "checkbox" || t === "radio") {
      return { ok: false, error: "element " + id + " is a " + t + " — use click to toggle it instead of " + action };
    }
    if (t === "file") {
      return { ok: false, error: "element " + id + " is a file input — use upload_file to put a file in it" };
    }
    return {
      ok: false,
      error: "element " + id + " is not a text input (input[type=" + (t || "non-text") + "] is not text-editable) — " + action + " only accepts text-like input, textarea or contenteditable",
    };
  }

  function fill(id, value) {
    var el = byId(id);
    if (!el) return notFound(id);
    if (isDisabled(el)) {
      return { ok: false, error: "element " + id + " is disabled" };
    }
    if (el.readOnly) {
      return { ok: false, error: "element " + id + " is read-only" };
    }
    if (!isTextInputControl(el)) return nonTextFillError(el, id, "fill");
    lastActionUrl = location.href;
    el.focus();
    // contenteditable regions hold text in textContent, not .value.
    if (isContentEditableEl(el)) {
      var ceText = value == null ? "" : strOf(value);
      el.textContent = ceText;
      el.dispatchEvent(new NAT.Event("input", { bubbles: true, composed: true }));
      el.dispatchEvent(new NAT.Event("change", { bubbles: true }));
      var ceNow = ceTextOf(el);
      var outCe = { ok: true, valueMatched: ceNow === ceText };
      if (!isPassword(el)) outCe.valueNow = short(ceNow);
      return outCe;
    }
    var tag = el.tagName.toLowerCase();
    if (tag === "input" || tag === "textarea") {
      // Use the NATIVE prototype setter (snapshotted at injection — a
      // redefined prototype setter would run page code) so React controlled
      // inputs treat this as a real user change — a direct `el.value = ...`
      // is rolled back by React's value tracker on the next render.
      var desc = VALUE_DESCS[tag] || null;
      var expected = value == null ? "" : strOf(value);
      if (desc && desc.set) {
        nativeCall(desc.set, el, expected);
      } else {
        el.value = expected;
      }
      el.dispatchEvent(new NAT.Event("input", { bubbles: true, composed: true }));
      el.dispatchEvent(new NAT.Event("change", { bubbles: true }));
      // Immediate read-back: the engine merges it into the tool result; the
      // 300ms actionProbe re-checks for framework rollbacks.
      var filled = { ok: true, valueMatched: strOf(el.value) === expected };
      if (!isPassword(el)) filled.valueNow = short(el.value);
      return filled;
    }
    return nonTextFillError(el, id, "fill");
  }

  // Per-character typing: fires keydown/keypress/input/keyup per char and
  // inserts via the native value setter (React-safe, same trick as fill).
  // Handles search suggestions, autocompletes, masked/validated inputs and
  // editors that rebuild state on each keystroke — cases where a single bulk
  // `fill` produces no effect. Returns ok plus the final value read-back.
  function typeText(id, value) {
    var el = byId(id);
    if (!el) return notFound(id);
    if (isDisabled(el)) {
      return { ok: false, error: "element " + id + " is disabled" };
    }
    if (el.readOnly) {
      return { ok: false, error: "element " + id + " is read-only" };
    }
    if (!isTextInputControl(el)) return nonTextFillError(el, id, "type");
    var isCE = isContentEditableEl(el);
    lastActionUrl = location.href;
    el.focus();
    var text = value == null ? "" : strOf(value);
    // Native value setter snapshotted at injection (see VALUE_DESCS).
    var desc = isCE ? null : VALUE_DESCS[el.tagName.toLowerCase()] || null;

    // `type` INSERTS at the caret — it never clears the field — so the
    // read-back checks the value the insertion should produce. Comparing the
    // final value with the typed text alone matched only an empty field and
    // reported every pre-filled one as "not written".
    // `<input type=number>` sanitizes intermediate strings ("-", "12.") to ""
    // on write (M33). Track a logical value + logical caret and compute each
    // step from THAT instead of reading back the browser-sanitized el.value.
    var isNumberInput =
      !isCE &&
      el.tagName === "INPUT" &&
      strOf(el.type || attrValue(el, "type") || "").toLowerCase() === "number";
    var logicalVal = "";
    var logicalPos = 0;
    var logicalEnd = 0;
    var expected = null;
    if (isCE) {
      var ceBefore = ceTextOf(el);
      var ceOff = ceCaretOffsets(el);
      expected = ceOff
        ? ceBefore.slice(0, ceOff[0]) + text + ceBefore.slice(ceOff[1])
        : ceBefore + text;
    } else {
      var s0 = strOf(el.value);
      var pos0 = el.selectionStart != null ? el.selectionStart : s0.length;
      var end0 = el.selectionEnd != null ? el.selectionEnd : s0.length;
      expected = s0.slice(0, pos0) + text + s0.slice(end0);
      logicalVal = s0;
      logicalPos = pos0;
      logicalEnd = end0;
    }

    function key(type, ch) {
      // keyCode/key mapping is approximate; sites listening for specific
      // keys per char are rare, the important part is the event ORDER.
      try {
        return el.dispatchEvent(new NAT.KeyboardEvent(type, {
          bubbles: true,
          cancelable: true,
          composed: true,
          key: ch,
          keyCode: ch ? ch.charCodeAt(0) : 0,
          which: ch ? ch.charCodeAt(0) : 0,
          view: el.ownerDocument.defaultView,
        }));
      } catch (e) {
        return true;
      }
    }
    function insertChar(ch) {
      if (isCE) {
        var n = el.ownerDocument.createTextNode(ch);
        var sel = el.ownerDocument.getSelection();
        if (sel && sel.rangeCount && el.contains(sel.anchorNode)) {
          var range = sel.getRangeAt(0);
          range.deleteContents();
          range.insertNode(n);
          range.setStartAfter(n);
          range.collapse(true);
          sel.removeAllRanges();
          sel.addRange(range);
        } else {
          el.appendChild(n);
        }
      } else {
        var s = isNumberInput ? logicalVal : strOf(el.value);
        var pos = isNumberInput
          ? logicalPos
          : (el.selectionStart != null ? el.selectionStart : s.length);
        var end = isNumberInput
          ? logicalEnd
          : (el.selectionEnd != null ? el.selectionEnd : s.length);
        var next = s.slice(0, pos) + ch + s.slice(end);
        if (isNumberInput) {
          // Advance logical state BEFORE writing sanitized DOM value so the
          // next char still sees "-" from "-", "." from "12.", etc.
          logicalVal = next;
          logicalPos = pos + ch.length;
          logicalEnd = logicalPos;
        }
        if (desc && desc.set) nativeCall(desc.set, el, next);
        else el.value = next;
        var np = pos + ch.length;
        try { el.setSelectionRange(np, np); } catch (e) {}
      }
    }

    // Iterate CODE POINTS, not UTF-16 code units: `text[i]` split an emoji /
    // non-BMP character into two lone surrogates, so the field ended up with
    // mojibake and `valueMatched` reported a rollback that never happened.
    var chars = nativeCall(NAT.arrayFrom, undefined, text);
    for (var i = 0; i < chars.length; i++) {
      var ch = chars[i];
      // Respect the page's own filters: a cancelled keydown/keypress means the
      // browser would not insert that character either (masked/validated
      // inputs). Swallowing the return value let typeText bypass preventDefault.
      if (!key("keydown", ch)) {
        key("keyup", ch);
        continue;
      }
      if (key("keypress", ch)) {
        try {
          insertChar(ch);
        } catch (e) {
          return {
            ok: false,
            error: "无法写入该元素（" + errText(e) + "）",
          };
        }
        el.dispatchEvent(new NAT.Event("input", { bubbles: true, composed: true }));
      }
      key("keyup", ch);
    }
    el.dispatchEvent(new NAT.Event("change", { bubbles: true }));
    var now = isCE ? ceTextOf(el) : strOf(el.value);
    // The follow-up probe (`actionProbe("type", …)`) re-checks this same value.
    lastTypeAction = { id: strOf(id), expected: expected };
    var typed = { ok: true };
    if (expected !== null) typed.valueMatched = now === expected;
    if (!isPassword(el)) typed.valueNow = short(now);
    if (isNumberInput && expected !== null && now !== expected) {
      typed.ok = false;
      typed.error = "number input value sanitized mismatch";
    }
    return typed;
  }

  // Text offsets of the caret inside a contenteditable element as
  // `[anchor, focus]` in ascending order, or null when the selection is not
  // inside `el` (an insertion then appends, see `typeText`).
  function ceCaretOffsets(el) {
    var doc = el.ownerDocument;
    var sel = doc.getSelection();
    if (!sel || !sel.rangeCount || !el.contains(sel.anchorNode)) return null;
    try {
      var r = doc.createRange();
      r.selectNodeContents(el);
      r.setEnd(sel.anchorNode, sel.anchorOffset);
      var a = r.toString().length;
      r.setEnd(sel.focusNode, sel.focusOffset);
      var f = r.toString().length;
      return a <= f ? [a, f] : [f, a];
    } catch (e) {
      return null;
    }
  }

  function short(s) {
    var v = s == null ? "" : strOf(s);
    if (v.length > 60) v = v.slice(0, 57) + "...";
    return v;
  }

  // Password fields never echo their value. Read-backs end up verbatim in
  // the agent's tool results (and from there in saved transcripts), which
  // would hand the model — and every log — the credential fill_secret went
  // out of its way to keep out of the context. What is still reported is
  // WHETHER a value landed (`valueMatched`, the mask in the element index).
  var PASSWORD_MASK = "••••••";

  function isPassword(el) {
    if (!el || el.tagName !== "INPUT") return false;
    var t = null;
    try {
      t = NAT.inputTypeGet ? nativeCall(NAT.inputTypeGet, el) : el.type;
    } catch (e) {
      t = attrValue(el, "type");
    }
    return strOf(t || "").toLowerCase() === "password";
  }

  function scroll(direction) {
    lastActionUrl = location.href;
    var amt = window.innerHeight * 0.8;
    if (direction === "up") window.scrollBy(0, -amt);
    else window.scrollBy(0, amt);
    return {
      ok: true,
      scrollY: (document.scrollingElement || document.documentElement).scrollTop,
    };
  }

  // Scroll an inner scroll container (modal, chat pane, overflow:auto box).
  function scrollElement(id, dy, dx) {
    var el = byId(id);
    if (!el) return notFound(id);
    lastActionUrl = location.href;
    el.scrollBy({ top: dy || 0, left: dx || 0, behavior: "auto" });
    return { ok: true, top: el.scrollTop, left: el.scrollLeft };
  }

  // Extract the article text as plain text (no markdown dependency injected).
  // Falls back to a heuristic main-content grab. Source-capped (M37) before
  // the bridge serializes the result across ExecuteScript and IPC.
  function extract(maxChars) {
    var main =
      document.querySelector("article") ||
      document.querySelector("main") ||
      document.querySelector('[role="main"]');
    var root = main || document.body;
    var text = root ? (root.innerText || nativeTextContent(root) || "").trim() : "";
    var limit =
      typeof maxChars === "number" && nativeIsFinite(maxChars) && maxChars > 0
        ? nativeCall(NAT.round, Math, maxChars)
        : 50000;
    var truncated = text.length > limit;
    var out = {
      url: location.href,
      title: (document.title || "").slice(0, 200),
      text: truncated ? text.slice(0, limit) : text,
    };
    if (truncated) out.truncated = true;
    return out;
  }

  // --- find in page ---------------------------------------------------------

  var FIND_MARK = "xb-find-mark";
  var findMarks = [];
  var findIndex = -1;

  function clearFind() {
    for (var i = 0; i < findMarks.length; i++) {
      var m = findMarks[i];
      var parent = m.parentNode;
      if (parent) {
        parent.replaceChild(document.createTextNode(m.textContent), m);
        parent.normalize();
      }
    }
    findMarks = [];
    findIndex = -1;
  }

  function escapeRegExp(s) {
    return nativeCall(NAT.strReplace, strOf(s), /[.*+?^${}()|[\]\\]/g, "\\$&");
  }

  // Advance past one code point (never split a surrogate pair) for zero-width
  // regex protection (R-044).
  function advanceStringPos(text, pos) {
    if (pos >= text.length) return text.length + 1;
    var cp = pos;
    try {
      if (NAT.strCodePointAt) cp = nativeCall(NAT.strCodePointAt, text, pos);
    } catch (e) { cp = pos; }
    return pos + (cp > 0xFFFF ? 2 : 1);
  }

  // Highlight all occurrences of `query` (case-insensitive, Unicode) and jump to
  // the next one. Returns {count, index} (1-based). Empty query clears marks.
  // Matches come from an escaped `giu` RegExp over ORIGINAL text and slice by
  // match[0] index/length — lowercasing first corrupts offsets for characters
  // like `İ` whose lowercase mapping expands to two code units (R-044).
  function findInPage(query, forward) {
    if (findMarks.length) clearFind();
    var qRaw = query == null ? "" : strOf(query);
    if (!qRaw || !document.body) return { count: 0, index: 0 };
    var pattern = escapeRegExp(qRaw);
    var re = new NAT.RegExp(pattern, "giu");

    var walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT, {
      acceptNode: function (node) {
        var p = node.parentElement;
        if (!p) return NodeFilter.FILTER_REJECT;
        var tag = p.tagName.toLowerCase();
        if (tag === "script" || tag === "style" || tag === "xb-find-mark")
          return NodeFilter.FILTER_REJECT;
        var value = node.nodeValue || "";
        re.lastIndex = 0;
        var hit = nativeCall(NAT.regExpExec, re, value) !== null;
        re.lastIndex = 0;
        return hit ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_REJECT;
      },
    });

    var nodes = [];
    var n;
    while ((n = walker.nextNode())) pushOf(nodes, n);

    for (var i = 0; i < nodes.length; i++) {
      var node = nodes[i];
      var text = strOf(node.nodeValue || "");
      var idx = 0;
      var matchedInNode = false;
      var frag = document.createDocumentFragment();
      re.lastIndex = 0;
      for (;;) {
        var m = nativeCall(NAT.regExpExec, re, text);
        if (!m) break;
        var pos = numOf(m.index) || 0;
        var len = strOf(m[0]).length;
        if (len === 0) {
          // Zero-width guard: always make forward progress and never emit an
          // empty highlight node.
          var nextPos = advanceStringPos(text, nativeCall(NAT.max, Math, pos, re.lastIndex));
          re.lastIndex = nextPos;
          if (nextPos > text.length) break;
          continue;
        }
        if (pos < idx) {
          // Overlapping/backward match guard (should not occur for literal giu
          // matches, kept defensive against unexpected regex semantics).
          re.lastIndex = advanceStringPos(text, pos);
          continue;
        }
        matchedInNode = true;
        if (pos > idx) frag.appendChild(document.createTextNode(nativeCall(NAT.strSlice, text, idx, pos)));
        var mark = document.createElement("xb-find-mark");
        mark.className = FIND_MARK;
        mark.style.cssText =
          "background:#ffe66b;color:#000;border-radius:2px;padding:0 1px;";
        mark.textContent = nativeCall(NAT.strSlice, text, pos, pos + len);
        frag.appendChild(mark);
        pushOf(findMarks, mark);
        idx = pos + len;
        if (re.lastIndex < idx) re.lastIndex = idx;
      }
      re.lastIndex = 0;
      if (!matchedInNode) continue;
      if (idx < text.length) frag.appendChild(document.createTextNode(nativeCall(NAT.strSlice, text, idx)));
      if (frag.childNodes.length) node.parentNode.replaceChild(frag, node);
    }

    var count = findMarks.length;
    if (!count) return { count: 0, index: 0 };
    findIndex = forward === false ? count - 1 : 0;
    highlightCurrent();
    return { count: count, index: findIndex + 1 };
  }

  function highlightCurrent() {
    for (var i = 0; i < findMarks.length; i++) {
      findMarks[i].style.background = i === findIndex ? "#ff9a3c" : "#ffe66b";
    }
    var cur = findMarks[findIndex];
    if (cur) {
      try { cur.scrollIntoView({ block: "center", behavior: "smooth" }); } catch (e) {}
    }
  }

  // Move to the next/previous match. Returns the new 1-based index.
  function findNext(forward) {
    if (!findMarks.length) return { count: 0, index: 0 };
    findIndex = forward === false
      ? (findIndex - 1 + findMarks.length) % findMarks.length
      : (findIndex + 1) % findMarks.length;
    highlightCurrent();
    return { count: findMarks.length, index: findIndex + 1 };
  }

  // --- structured extraction (crawler / analytics) -------------------------

  var MAX_EXTRACT_ROWS = 2000;
  var MAX_EXTRACT_COLS = 100;
  var MAX_FIELD_CHARS = 2000;

  function extractFieldValue(el, field, markCut) {
    var v = field.attr
      ? (getAttr(el, field.attr) || "")
      : (el.innerText || nativeTextContent(el) || "").trim();
    if (v.length > MAX_FIELD_CHARS) {
      if (markCut) markCut();
      return v.slice(0, MAX_FIELD_CHARS);
    }
    return v;
  }

  // Resolve a single field from a container element.
  // field = { selector, attr?, text? } where attr is "href"/"src"/... and text
  // defaults to innerText. Returns "" if not found (capped at MAX_FIELD_CHARS).
  function readField(container, field, markCut) {
    var el = field.selector ? container.querySelector(field.selector) : container;
    if (!el) return "";
    return extractFieldValue(el, field, markCut);
  }

  // Extract a list of records from a list page.
  // opts = { selector, fields: { name: {selector, attr?} } }
  // Each element matching `selector` becomes one record; `fields` maps output
  // keys to {selector, attr?} resolved relative to that element. Row/cell counts
  // are capped at source (M37); `truncated: true` is added only when cut.
  function extractAll(opts) {
    opts = opts || {};
    var sel = opts.selector || opts.container;
    var fields = opts.fields || {};
    var containers;
    try {
      containers = sel ? nativeCall(NAT.arrayFrom, undefined, document.querySelectorAll(sel)) : [];
    } catch (e) {
      // An invalid selector used to throw out of the whole eval; the engine
      // then surfaced a bare `null` with no explanation.
      return { error: "invalid selector: " + sel, count: 0, rows: [], url: location.href };
    }
    var truncated = containers.length > MAX_EXTRACT_ROWS;
    var markCut = function () { truncated = true; };
    var chosen = truncated ? nativeCall(NAT.arrSlice, containers, 0, MAX_EXTRACT_ROWS) : containers;
    var rows;
    try {
      var keys = ownKeys(fields);
      if (keys.length > MAX_EXTRACT_COLS) truncated = true;
      rows = chosen.map(function (c) {
        var row = newDict();
        for (var ki = 0; ki < keys.length && ki < MAX_EXTRACT_COLS; ki++) {
          var key = keys[ki];
          row[key] = readField(c, fields[key] || {}, markCut);
        }
        return row;
      });
    } catch (e) {
      return { error: "invalid field selector: " + (e && e.message), count: 0, rows: [], url: location.href };
    }
    var out = { count: rows.length, rows: rows, url: location.href };
    if (truncated) out.truncated = true;
    return out;
  }

  // Extract a single record (one container) by selector + fields.
  function extractStructured(opts) {
    opts = opts || {};
    var root;
    try {
      root = opts.selector ? document.querySelector(opts.selector) : document.body;
    } catch (e) {
      return { error: "invalid selector: " + opts.selector, found: false, row: {}, url: location.href };
    }
    if (!root) return { found: false, row: {}, url: location.href };
    var fields = opts.fields || {};
    var row = newDict();
    var truncated = false;
    var markCut = function () { truncated = true; };
    try {
      var keys = ownKeys(fields);
      if (keys.length > MAX_EXTRACT_COLS) truncated = true;
      for (var ki = 0; ki < keys.length && ki < MAX_EXTRACT_COLS; ki++) {
        var key = keys[ki];
        row[key] = readField(root, fields[key] || {}, markCut);
      }
    } catch (e) {
      return { error: "invalid field selector: " + (e && e.message), found: false, row: {}, url: location.href };
    }
    var out = { found: true, row: row, url: location.href };
    if (truncated) out.truncated = true;
    return out;
  }

  // Extract a <table> to { headers: [...], rows: [[...]] }. Handles colspan by
  // repeating the last header value into merged cells. Capped at source (M37).
  function extractTable(opts) {
    opts = opts || {};
    var table;
    try {
      table = document.querySelector(opts.selector || "table");
    } catch (e) {
      return { error: "invalid selector: " + opts.selector, found: false, headers: [], rows: [], url: location.href };
    }
    if (!table) return { found: false, headers: [], rows: [], url: location.href };
    var headers = [];
    var truncated = false;
    var thead = table.querySelector("thead");
    var firstRow = (thead && thead.querySelector("tr")) || table.querySelector("tr");
    if (firstRow) {
      var hCells = firstRow.querySelectorAll("th,td");
      if (hCells.length > MAX_EXTRACT_COLS) truncated = true;
      for (var h = 0; h < hCells.length && h < MAX_EXTRACT_COLS; h++) {
        var hv = (hCells[h].innerText || nativeTextContent(hCells[h]) || "").trim();
        if (hv.length > MAX_FIELD_CHARS) {
          hv = hv.slice(0, MAX_FIELD_CHARS);
          truncated = true;
        }
        nativeCall(NAT.arrPush, headers, hv);
      }
    }
    var body = table.querySelector("tbody") || table;
    var trs = body.querySelectorAll("tr");
    var rows = [];
    for (var i = 0; i < trs.length; i++) {
      var tr = trs[i];
      if (tr === firstRow) continue;
      if (rows.length >= MAX_EXTRACT_ROWS) {
        truncated = true;
        break;
      }
      var cells = tr.querySelectorAll("td,th");
      if (cells.length > MAX_EXTRACT_COLS) truncated = true;
      var row = [];
      for (var j = 0; j < cells.length && j < MAX_EXTRACT_COLS; j++) {
        var cv = (cells[j].innerText || nativeTextContent(cells[j]) || "").trim();
        if (cv.length > MAX_FIELD_CHARS) {
          cv = cv.slice(0, MAX_FIELD_CHARS);
          truncated = true;
        }
        nativeCall(NAT.arrPush, row, cv);
      }
      nativeCall(NAT.arrPush, rows, row);
    }
    var out = { found: true, headers: headers, rows: rows, url: location.href };
    if (truncated) out.truncated = true;
    return out;
  }

  // Extract all links on the page (optionally scoped by selector).
  function extractLinks(opts) {
    opts = opts || {};
    var scope;
    try {
      scope = opts.selector ? document.querySelector(opts.selector) : document;
    } catch (e) {
      return { error: "invalid selector: " + opts.selector, count: 0, links: [], url: location.href };
    }
    var root = scope || document;
    var anchors = root.querySelectorAll("a[href]");
    var links = [];
    var truncated = anchors.length > MAX_EXTRACT_ROWS;
    for (var i = 0; i < anchors.length && i < MAX_EXTRACT_ROWS; i++) {
      var a = anchors[i];
      var ltext = (a.innerText || nativeTextContent(a) || "").trim();
      var lhref = strOf(a.href || "");
      if (ltext.length > 120 || lhref.length > 2048) truncated = true;
      nativeCall(NAT.arrPush, links, {
        text: ltext.slice(0, 120),
        href: lhref.slice(0, 2048),
      });
    }
    var out = { count: links.length, links: links, url: location.href };
    if (truncated) out.truncated = true;
    return out;
  }

  // --- waiting primitives (SPA / pagination) --------------------------------

  // Wait for a selector to reach a given state (Playwright-style):
  //   attached  — present in the DOM (any visibility)
  //   visible   — attached and visible (default)
  //   hidden    — attached but hidden
  //   detached  — absent from the DOM
  function waitForSelector(selector, timeout, state) {
    timeout = timeout == null ? 8000 : nativeCall(NAT.max, Math, 0, numOf(timeout) || 0);
    state = state || "visible";
    // Validate selector syntax up front (L05): an invalid selector must REJECT
    // (armSlot stores {error: ...} and Rust wait_checked rejects) instead of
    // being swallowed as "element absent" -> immediate found:true on detached.
    try {
      document.querySelector(selector);
    } catch (e) {
      return new NAT.Promise(function (_resolve, reject) {
        try { reject(new NAT.Error("invalid selector: " + selector + " (" + errText(e) + ")")); }
        catch (err) { reject(new NAT.Error("invalid selector: " + selector)); }
      });
    }
    return cancellablePromise(function (resolve) {
      var invalidSelector = false;
      var done = false;
      var obs = null;
      var timer = null;
      function cleanup() {
        if (timer !== null) { try { clearLater(timer); } catch (e) {} timer = null; }
        if (obs) { try { obs.disconnect(); } catch (e) {} obs = null; }
      }
      function finish(result) {
        if (done) return;
        done = true;
        cleanup();
        resolve(result);
      }
      function satisfied() {
        if (invalidSelector) return false;
        var el = null;
        try { el = document.querySelector(selector); } catch (e) { invalidSelector = true; return false; }
        if (state === "attached") return !!el;
        if (state === "detached") return !el;
        if (state === "hidden") return !!el && !visible(el);
        return !!el && visible(el);
      }
      if (satisfied()) { finish({ found: true, state: state }); return null; }
      var start = Date.now();
      if (typeof NAT.MutationObserver === "function" && document.documentElement) {
        obs = new NAT.MutationObserver(function () {
          if (done) return;
          if (satisfied()) {
            finish({ found: true, state: state });
          } else if (Date.now() - start > timeout) {
            finish({ found: false, state: state });
          }
        });
        try {
          obs.observe(document.documentElement, {
            childList: true,
            subtree: true,
            attributes: true,
            attributeFilter: ["class", "style", "hidden"],
          });
        } catch (e) {
          try { obs.disconnect(); } catch (e2) {}
          obs = null;
        }
      }
      // Hard timeout fallback in case MutationObserver stalls or is absent.
      timer = later(function () {
        timer = null;
        finish({ found: satisfied(), state: state });
      }, timeout);
      return function cancelSelectorWait() {
        finish({ found: false, state: state, cancelled: true });
      };
    });
  }

  // Wait for the document to reach readyState "complete" (the documented
  // semantics). Resolving on "interactive" made wait_for_load report success
  // while resources were still streaming and JS was still mutating the page.
  function waitForLoad(timeout) {
    timeout = timeout == null ? 15000 : nativeCall(NAT.max, Math, 0, numOf(timeout) || 0);
    return cancellablePromise(function (resolve) {
      var timeoutId = null;
      var settleId = null;
      var done = false;
      function cleanup() {
        if (timeoutId !== null) { try { clearLater(timeoutId); } catch (e) {} timeoutId = null; }
        if (settleId !== null) { try { clearLater(settleId); } catch (e) {} settleId = null; }
        window.removeEventListener("load", onLoad);
      }
      function finish(ready, cancelled) {
        if (done) return;
        done = true;
        cleanup();
        var out = { ready: ready };
        if (cancelled) out.cancelled = true;
        resolve(out);
      }
      function onLoad() {
        if (done) return;
        // Cancel the hard timeout first: a load landing just before it used
        // to lose the race and report ready:false.
        if (timeoutId !== null) {
          try { clearLater(timeoutId); } catch (e) {}
          timeoutId = null;
        }
        settleId = later(function () { finish(true, false); }, 300);
      }
      if (document.readyState === "complete") {
        // Small settle delay for late JS rendering.
        settleId = later(function () { finish(true, false); }, 300);
      } else {
        window.addEventListener("load", onLoad, { once: true });
        timeoutId = later(function () { finish(false, false); }, timeout);
      }
      return function cancelLoadWait() { finish(false, true); };
    });
  }

  // Wait until location.href contains `substring` (polling — handles SPA
  // navigations that never fire a full load event).
  function waitForUrl(substring, timeout) {
    timeout = timeout == null ? 10000 : nativeCall(NAT.max, Math, 0, numOf(timeout) || 0);
    var start = Date.now();
    return cancellablePromise(function (resolve) {
      var timer = null;
      var done = false;
      function finish(out) {
        if (done) return;
        done = true;
        if (timer !== null) { try { clearLater(timer); } catch (e) {} timer = null; }
        resolve(out);
      }
      function poll() {
        if (done) return;
        timer = null;
        if (!substring || location.href.indexOf(substring) !== -1) {
          finish({ matched: true, url: location.href });
        } else if (Date.now() - start > timeout) {
          finish({ matched: false, url: location.href });
        } else {
          timer = later(poll, 200);
        }
      }
      poll();
      return function cancelUrlWait() { finish({ matched: false, url: location.href, cancelled: true }); };
    });
  }

  // Wait until the page's visible body text contains `text` (case-insensitive,
  // 200ms polling). Catches outcomes that only show up as text — an error
  // message, a success toast, an updated price — which wait_for_selector's DOM
  // states cannot express.
  function waitForText(text, timeout) {
    timeout = timeout == null ? 10000 : nativeCall(NAT.max, Math, 0, numOf(timeout) || 0);
    var needle = strOf(text || "").toLowerCase();
    var start = Date.now();
    return cancellablePromise(function (resolve) {
      var timer = null;
      var done = false;
      function finish(out) {
        if (done) return;
        done = true;
        if (timer !== null) { try { clearLater(timer); } catch (e) {} timer = null; }
        resolve(out);
      }
      function poll() {
        if (done) return;
        timer = null;
        var bodyText = (document.body && document.body.innerText ? document.body.innerText : "");
        if (!needle || bodyText.toLowerCase().indexOf(needle) !== -1) {
          finish({ found: true, text: short(bodyText) });
        } else if (Date.now() - start > timeout) {
          finish({ found: false, text: short(bodyText) });
        } else {
          timer = later(poll, 200);
        }
      }
      poll();
      return function cancelTextWait() { finish({ found: false, text: "", cancelled: true }); };
    });
  }

  // Scope of network-idle tracking (R-042): fetch/XHR in-flight counts and body
  // reads are tracked exactly; other subresources (img/script/css/…) are only
  // observed through Resource Timing COMPLETIONS (quiet clock), never counted
  // as in-flight. Callers must not read `idle:true` as "all browser subresources
  // finished". Old fields (`idle`, `pending`, `sinceLast`, `tracked`) are kept.
  var NETWORK_IDLE_SCOPE = "fetch/XHR in-flight + bodies + resource timing completions";
  function withNetworkIdleScope(out) {
    out.scope = NETWORK_IDLE_SCOPE;
    out.trackedSubresources = false;
    return out;
  }

  // Wait until tracked network activity settles: no tracked requests in flight
  // AND no tracked fetch/XHR or resource-timing completion within `quietMs`.
  // When global automation is off, leases a temporary NETWORK-ONLY capture (no
  // console or dialog interception) for the wait and restores it when the last
  // waiter finishes.
  function waitForNetworkIdle(timeout, quietMs, leaseId) {
    timeout = timeout == null ? 15000 : nativeCall(NAT.max, Math, 0, numOf(timeout) || 0);
    quietMs = quietMs == null ? 800 : nativeCall(NAT.max, Math, 0, numOf(quietMs) || 0);
    var start = Date.now();
    var leaseKey = leaseId == null ? "" : strOf(leaseId);
    if (leaseKey !== "") {
      // Re-armed setup eval with the same lease id: retire the earlier JS
      // waiter first so lease count and map entry never double-register.
      var previous = mapGet(networkIdleByKey, leaseKey);
      if (previous) previous();
    }
    networkIdleLeases++;
    try {
      if (!networkInstalled) installNetworkCapture();
    } catch (e) {
      networkIdleLeases = nativeCall(NAT.max, Math, 0, networkIdleLeases - 1);
      return nativeCall(NAT.resolve, NAT.Promise, withNetworkIdleScope({
        idle: false,
        pending: 0,
        sinceLast: 0,
        tracked: false,
        error: "could not install network tracking: " + ((e && e.message) || e),
      }));
    }
    return cancellablePromise(function (resolve) {
      var finished = false;
      var pollTimer = null;
      function done(out) {
        if (finished) return;
        finished = true;
        if (pollTimer !== null) { try { clearLater(pollTimer); } catch (e) {} pollTimer = null; }
        if (leaseKey !== "" && mapGet(networkIdleByKey, leaseKey) === cancelThis) {
          mapDelete(networkIdleByKey, leaseKey);
        }
        networkIdleLeases = nativeCall(NAT.max, Math, 0, networkIdleLeases - 1);
        if (networkIdleLeases === 0 && !automationOn) restoreNetworkCapture();
        resolve(withNetworkIdleScope(out));
      }
      function cancelThis() {
        done({
          idle: false,
          pending: pendingRequests + pendingBodies,
          sinceLast: Date.now() - lastNetworkTime,
          tracked: true,
          cancelled: true,
        });
      }
      if (leaseKey !== "") mapSet(networkIdleByKey, leaseKey, cancelThis);
      (function poll() {
        if (finished) return;
        pollTimer = null;
        var sinceLast = Date.now() - lastNetworkTime;
        var pending = pendingRequests + pendingBodies;
        if (pending === 0 && sinceLast >= quietMs) {
          done({ idle: true, pending: 0, sinceLast: sinceLast, tracked: true });
        } else if (Date.now() - start > timeout) {
          done({ idle: false, pending: pending, sinceLast: sinceLast, tracked: true });
        } else {
          pollTimer = later(poll, 200);
        }
      })();
      return cancelThis;
    });
  }

  // Rust Drop guard calls this when its wait future finishes/cancels/drops, so
  // temporary network-only wrappers never linger after the caller stopped.
  function cancelNetworkIdleWait(leaseId) {
    var fn = mapGet(networkIdleByKey, strOf(leaseId));
    if (fn) fn();
    return { cancelled: !!fn };
  }

  // --- extra interactions ----------------------------------------------------

  // Read attributes of an indexed element. Password controls never expose their
  // credential through the generic attribute reader (R-011).
  function getAttrs(id, attrs) {
    var el = byId(id);
    if (!el) return notFound(id);
    var out = {};
    var list = attrs || [];
    for (var i = 0; i < list.length; i++) {
      var a = strOf(list[i]);
      var v = attrValue(el, a);
      if (a.toLowerCase() === "value" && isPassword(el)) {
        v = v !== null || (el.value ? strOf(el.value) : "") ? PASSWORD_MASK : "";
      }
      nativeCall(NAT.defineProperty, undefined, out, a, {
        value: v, enumerable: true, configurable: true, writable: true,
      });
    }
    return { ok: true, attrs: out };
  }

  // Select an <option> in a <select> — by value first, else by visible label
  // text (labels often differ from values, e.g. "United States" vs "us").
  var lastSelectAction = null;
  // `{ id, expected }` of the last `typeText`: `actionProbe("type")` re-reads
  // the element against the value that insertion should have produced.
  var lastTypeAction = null;

  function selectOption(id, value, label) {
    var el = byId(id);
    if (!el) return notFound(id);
    if (el.tagName !== "SELECT") {
      return { ok: false, selectedMatched: false, error: "element " + id + " is not a <select>" };
    }
    if (isDisabled(el)) {
      return { ok: false, selectedMatched: false, error: "element " + id + " is disabled" };
    }
    lastActionUrl = location.href;
    var opts = el.options;
    function optionDisabled(o) {
      if (isDisabled(o) || o.disabled) return true;
      var parent = o.parentElement;
      return !!(parent && parent.tagName === "OPTGROUP" &&
        (parent.disabled || attrValue(parent, "disabled") !== null));
    }
    // `null`/`undefined` = not supplied; `""` is a REAL option value.
    var hasValue = value !== null && value !== undefined;
    var hasLabel = label !== null && label !== undefined;
    var target = null;
    var disabledMatch = false;
    var i;
    if (hasValue) {
      var vs = strOf(value);
      for (i = 0; i < opts.length; i++) {
        if (strOf(opts[i].value) === vs) {
          if (optionDisabled(opts[i])) disabledMatch = true;
          else { target = opts[i]; break; }
        }
      }
    }
    if (!target && hasLabel) {
      var lw = strOf(label).trim().toLowerCase();
      for (i = 0; i < opts.length; i++) {
        if (strOf(opts[i].text).trim().toLowerCase() === lw) {
          if (optionDisabled(opts[i])) disabledMatch = true;
          else { target = opts[i]; break; }
        }
      }
    }
    if (!target) {
      var baseMsg = disabledMatch
        ? "matching option is disabled (or inside a disabled <optgroup>)"
        : "no option matching value '" + (hasValue ? strOf(value) : "") + "'" +
          (hasLabel ? " or label '" + strOf(label) + "'" : "");
      return {
        ok: false,
        selectedMatched: false,
        valueMatched: false,
        error: baseMsg,
      };
    }
    try {
      var sdesc = VALUE_DESCS.select;
      if (sdesc && sdesc.set) nativeCall(sdesc.set, el, strOf(target.value));
      else el.value = target.value;
      // Native value setter picks the first option with that value; make the
      // exact target option selected too (duplicate values stay exact).
      target.selected = true;
      el.dispatchEvent(new NAT.Event("input", { bubbles: true }));
      el.dispatchEvent(new NAT.Event("change", { bubbles: true }));
    } catch (e) {
      return { ok: false, selectedMatched: false, valueMatched: false, error: "failed to select option: " + errText(e) };
    }
    // Read back the REAL DOM selection AFTER input/change handlers ran — never
    // echo target.value as if it necessarily survived.
    var current = el.selectedIndex >= 0 ? el.options[el.selectedIndex] : null;
    var valueMatched = !!current && strOf(el.value) === strOf(target.value);
    // The selection stuck when the very same option is selected — or, if a
    // change handler re-rendered the option list, when the freshly built option
    // carrying the requested value is (same value, new DOM node). A handler
    // that moved the selection to ANOTHER value fails both.
    var selectedMatched = current === target || valueMatched;
    lastSelectAction = { id: strOf(id), value: strOf(target.value), opt: target };
    var out = {
      ok: selectedMatched,
      selected: current ? current.value : el.value,
      text: current ? strOf(current.text).trim().slice(0, 80) : "",
      selectedIndex: el.selectedIndex,
      selectedMatched: selectedMatched,
      valueMatched: valueMatched,
    };
    if (!selectedMatched) {
      out.error = "selection was changed by page handlers (selected a different option)";
    }
    return out;
  }

  var KEYCODES = {
    enter: 13, return: 13, escape: 27, esc: 27, tab: 9, backspace: 8,
    delete: 46, del: 46, insert: 45, home: 36, end: 35, pageup: 33,
    pagedown: 34, arrowup: 38, up: 38, arrowdown: 40, down: 40, arrowleft: 37,
    left: 37, arrowright: 39, right: 39, space: 32, " ": 32, shift: 16,
    control: 17, ctrl: 17, alt: 18, capslock: 20, meta: 91, win: 91,
    f1: 112, f2: 113, f3: 114, f4: 115, f5: 116, f6: 117,
    f7: 118, f8: 119, f9: 120, f10: 121, f11: 122, f12: 123,
  };

  // Canonical KeyboardEvent.key / .code for the NAMED keys. A synthetic event
  // carries exactly what we put in the init dict, and pages overwhelmingly
  // branch on `e.key === "Enter"` / `"ArrowUp"` rather than on the legacy
  // keyCode — so passing the lowercase name through made press_key("enter")
  // a silent no-op on every such page (React search boxes, chat inputs, …)
  // while the engine still reported "pressed enter".
  var KEY_NAMES = {
    enter: ["Enter", "Enter"], "return": ["Enter", "Enter"],
    escape: ["Escape", "Escape"], esc: ["Escape", "Escape"],
    tab: ["Tab", "Tab"], backspace: ["Backspace", "Backspace"],
    delete: ["Delete", "Delete"], del: ["Delete", "Delete"],
    insert: ["Insert", "Insert"], home: ["Home", "Home"], end: ["End", "End"],
    pageup: ["PageUp", "PageUp"], pagedown: ["PageDown", "PageDown"],
    arrowup: ["ArrowUp", "ArrowUp"], up: ["ArrowUp", "ArrowUp"],
    arrowdown: ["ArrowDown", "ArrowDown"], down: ["ArrowDown", "ArrowDown"],
    arrowleft: ["ArrowLeft", "ArrowLeft"], left: ["ArrowLeft", "ArrowLeft"],
    arrowright: ["ArrowRight", "ArrowRight"], right: ["ArrowRight", "ArrowRight"],
    space: [" ", "Space"], " ": [" ", "Space"],
    shift: ["Shift", "ShiftLeft"], control: ["Control", "ControlLeft"],
    ctrl: ["Control", "ControlLeft"], alt: ["Alt", "AltLeft"],
    capslock: ["CapsLock", "CapsLock"], meta: ["Meta", "MetaLeft"],
    win: ["Meta", "MetaLeft"], cmd: ["Meta", "MetaLeft"],
    f1: ["F1", "F1"], f2: ["F2", "F2"], f3: ["F3", "F3"], f4: ["F4", "F4"],
    f5: ["F5", "F5"], f6: ["F6", "F6"], f7: ["F7", "F7"], f8: ["F8", "F8"],
    f9: ["F9", "F9"], f10: ["F10", "F10"], f11: ["F11", "F11"], f12: ["F12", "F12"],
  };

  // Dispatch keydown/keypress/keyup for a named key, supporting modifier
  // combos ("ctrl+enter", "alt+shift+1"). Populates the legacy keyCode/which
  // fields for sites that still branch on them.
  function pressKey(key) {
    // Parse '+' by hand so a literal plus survives as the main key ("ctrl++",
    // "+"): splitting on '+' and dropping the empties turned those into
    // "only modifiers given". '-' stays a normal character ("ctrl+-" zooms
    // out). Mirrors the real-key path in agent/input.rs.
    var raw = strOf(key || "");
    var parts = [];
    var cur = "";
    for (var i = 0; i < raw.length; i++) {
      if (raw[i] === "+" && cur.trim() !== "") {
        pushOf(parts, cur.trim().toLowerCase());
        cur = "";
      } else {
        cur += raw[i];
      }
    }
    var tail = cur.trim().toLowerCase();
    if (tail !== "") pushOf(parts, tail);
    else if (parts.length && raw.charAt(raw.length - 1) === "+") pushOf(parts, "+");
    if (!parts.length) return { ok: false, error: "empty key" };
    var ctrl = false, shift = false, alt = false, meta = false, main = null;
    for (var j = 0; j < parts.length; j++) {
      var p = parts[j];
      if (p === "ctrl" || p === "control") ctrl = true;
      else if (p === "shift") shift = true;
      else if (p === "alt") alt = true;
      else if (p === "meta" || p === "win" || p === "cmd") meta = true;
      else if (main === null) main = p;
      else return { ok: false, error: "unexpected key: " + p };
    }
    if (!main) return { ok: false, error: "missing key (only modifiers given)" };
    if (keyProbeBaseline) stopEntryObserver(keyProbeBaseline);
    keyProbeBaseline = newProbeBaseline(null);
    lastActionUrl = location.href;
    var keyCode = KEYCODES[main];
    var keyValue = main;
    var codeValue = main;
    var named = KEY_NAMES[main];
    if (named) {
      keyValue = named[0];
      codeValue = named[1];
    } else if (main.length === 1) {
      // A printable key: `key` is the character itself (its shifted form when
      // Shift is held), `code` is the PHYSICAL key ("KeyA", "Digit1", …).
      if (main === "-" || main === "_") {
        keyCode = 189; // VK_OEM_MINUS
        codeValue = "Minus";
        keyValue = shift ? "_" : "-";
      } else if (main === "=" || main === "+") {
        keyCode = 187; // VK_OEM_PLUS
        codeValue = "Equal";
        keyValue = shift ? "+" : "=";
      } else {
        // OEM punctuation must use the real virtual-key code (e.g. "." is 190,
        // NOT its ASCII 46 — keyCode 46 is the Delete key on legacy sites).
        var OEM = {
          ".": [190, "Period"], ",": [188, "Comma"], "/": [191, "Slash"],
          ";": [186, "Semicolon"], "'": [222, "Quote"], "[": [219, "BracketLeft"],
          "]": [221, "BracketRight"], "\\": [220, "Backslash"], "`": [192, "Backquote"],
        };
        var oem = OEM[main];
        if (oem) {
          keyCode = oem[0];
          codeValue = oem[1];
          keyValue = main;
        } else {
          if (!keyCode) keyCode = main.toUpperCase().charCodeAt(0);
        }
        if (/[a-z]/.test(main)) {
          codeValue = "Key" + main.toUpperCase();
          keyValue = shift ? main.toUpperCase() : main;
        } else if (/[0-9]/.test(main)) {
          codeValue = "Digit" + main;
        }
      }
    }
    if (shift && main.length === 1) {
      // Shifted printable symbols (US layout): key must be the character the
      // page sees ("!" not "1"), while code/keyCode stay the physical key.
      var SHIFT_SYMBOLS = {
        "1": "!", "2": "@", "3": "#", "4": "$", "5": "%",
        "6": "^", "7": "&", "8": "*", "9": "(", "0": ")",
        "-": "_", "=": "+", "[": "{", "]": "}", "\\": "|",
        ";": ":", "'": '"', ",": "<", ".": ">", "/": "?", "`": "~",
      };
      if (SHIFT_SYMBOLS[main]) keyValue = SHIFT_SYMBOLS[main];
    }
    var opts = {
      bubbles: true,
      cancelable: true,
      composed: true,
      key: keyValue,
      code: codeValue,
      ctrlKey: ctrl,
      shiftKey: shift,
      altKey: alt,
      metaKey: meta,
    };
    // Resolve focus through BOTH same-origin iframes and open shadow roots
    // (document.activeElement on a shadow host hides the inner focused input).
    var el = null;
    try { el = activeElementDeep(document, 0); } catch (e) { el = null; }
    el = el || document.body;
    // Whether a page handler cancelled the key (its default action). A
    // synthetic event has no default action to cancel, but the flag still
    // tells a caller whether anyone took charge of the key — `intentSearch`
    // decides on it whether to submit the form natively.
    var defaultPrevented = false;
    ["keydown", "keypress", "keyup"].forEach(function (type) {
      var ev = new NAT.KeyboardEvent(type, opts);
      // keyCode/which aren't in the KeyboardEventInit dict — attach explicitly.
      try {
        nativeCall(NAT.defineProperty, Object, ev, "keyCode", { value: keyCode });
        nativeCall(NAT.defineProperty, Object, ev, "which", { value: keyCode });
      } catch (e) {}
      if (type !== "keyup" && !el.dispatchEvent(ev)) defaultPrevented = true;
    });
    return { ok: true, defaultPrevented: defaultPrevented };
  }

  // Effect probe for pressKey: a URL change or any DOM mutation since the key
  // was dispatched. Keys whose effect is invisible to the DOM (focus moves,
  // caret / selection changes) report false — the engine says so instead of
  // claiming the key worked.
  function keyProbe() {
    var entry = keyProbeBaseline;
    return {
      urlChanged: entry ? location.href !== entry.url : location.href !== lastActionUrl,
      domChanged: entryDomChanged(entry),
      // Action-scoped tracking covers keys even with global automation off.
      tracked: entry ? (entry.tracked || !!changeObs) : !!changeObs,
    };
  }

  // Hover an indexed element (for menus that reveal on hover). Pointer events
  // first (modern handlers), then mouse events (legacy ones). CSS :hover
  // itself needs a REAL pointer — the engine escalates to an OS-level mouse
  // move via hoverProbe when the synthetic hover had no effect.
  var hoverBaseline = null; // {count, expanded, url} captured at hover time

  function hover(id) {
    var el = byId(id);
    if (!el) return notFound(id);
    lastActionUrl = location.href;
    // Baseline for the effect probe: indexed-element count + the target's
    // aria-expanded. A hover that opens a menu adds actionable elements or
    // flips aria-expanded — the engine polls hoverProbe() for exactly that.
    hoverBaseline = {
      count: mapSize(idMap),
      expanded: el.getAttribute("aria-expanded"),
      url: location.href,
    };
    var r = el.getBoundingClientRect();
    var cx = r.left + r.width / 2;
    var cy = r.top + r.height / 2;
    var common = { bubbles: true, cancelable: true, clientX: cx, clientY: cy };
    try { el.dispatchEvent(new NAT.PointerEvent("pointerover", common)); } catch (e) {}
    try { el.dispatchEvent(new NAT.PointerEvent("pointerenter", common)); } catch (e) {}
    try { el.dispatchEvent(new NAT.PointerEvent("pointermove", common)); } catch (e) {}
    el.dispatchEvent(new NAT.MouseEvent("mouseover", common));
    el.dispatchEvent(new NAT.MouseEvent("mouseenter", common));
    el.dispatchEvent(new NAT.MouseEvent("mousemove", common));
    return { ok: true };
  }

  // Effect probe for hover: menu revealed (new actionable elements indexed),
  // aria-expanded flipped, or navigation. Called by the engine ~300ms after
  // hover(). `reindex` triggers a fresh index() so lazy menu items get ids.
  function hoverProbe(id, reindex) {
    if (reindex) index();
    var el = mapGet(idMap, strOf(id));
    var b = hoverBaseline || {};
    var expanded = el ? el.getAttribute("aria-expanded") : undefined;
    return {
      revealed: mapSize(idMap) > (b.count || 0),
      expandedChanged: expanded !== undefined && expanded !== b.expanded,
      urlChanged: location.href !== (b.url || ""),
    };
  }

  // Upload a file into an <input type=file>. The bytes arrive as base64 (read
  // by Rust from disk); we rebuild a real File so the site sees a genuine
  // selection via DataTransfer + change event.
  function uploadFile(id, name, base64, mime) {
    var el = byId(id);
    if (!el) return notFound(id);
    lastActionUrl = location.href;
    if (el.tagName.toLowerCase() !== "input" || el.type !== "file") {
      return { ok: false, error: "element " + id + " is not a file input" };
    }
    if (isDisabled(el)) {
      return { ok: false, error: "file input is disabled" };
    }
    var bytes;
    try {
      var bin = nativeCall(NAT.atob, window, strOf(base64 || ""));
      bytes = new NAT.Uint8Array(bin.length);
      for (var i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    } catch (e) {
      return { ok: false, error: "bad base64 payload" };
    }
    var dt;
    var file = null;
    try {
      file = new NAT.File([bytes], name || "upload.bin", { type: mime || "" });
      var DTCtor = NAT.DataTransfer || window.DataTransfer;
      dt = new DTCtor();
      dt.items.add(file);
    } catch (e) {
      return { ok: false, error: "cannot construct file selection: " + errText(e) };
    }
    try {
      el.files = dt.files;
    } catch (e) {
      return { ok: false, error: "cannot set files on input: " + errText(e) };
    }
    if (!el.files || !el.files.length) {
      return { ok: false, error: "file input did not accept the file (files list is empty)" };
    }
    el.dispatchEvent(new NAT.Event("input", { bubbles: true }));
    el.dispatchEvent(new NAT.Event("change", { bubbles: true }));
    // Re-read AFTER events: page validation on input/change may reject, clear,
    // or swap the selection; never report the just-constructed File metadata.
    var filesNow = el.files;
    if (!el.isConnected || !filesNow || !filesNow.length) {
      return {
        ok: false,
        error: !el.isConnected
          ? "file input was removed during change"
          : "page rejected or cleared file selection on change",
        count: filesNow ? filesNow.length : 0,
      };
    }
    var kept = null;
    for (var j = 0; j < filesNow.length; j++) {
      var f = filesNow[j];
      if (f && strOf(f.name) === strOf(file.name) && numOf(f.size) === numOf(file.size)) {
        kept = f;
        break;
      }
    }
    if (!kept) {
      return {
        ok: false,
        error: "page replaced the uploaded file with a different selection on change",
        count: filesNow.length,
        name: filesNow[0] ? strOf(filesNow[0].name) : "",
      };
    }
    return {
      ok: true,
      name: strOf(kept.name),
      size: kept.size,
      count: filesNow.length,
      filesMatched: true,
    };
  }

  var lastDragRect = null;

  function makeDataTransfer() {
    if (NAT.DataTransfer) {
      try { return new NAT.DataTransfer(); } catch (e) {}
    }
    // Minimal DataTransfer-compatible bag for engines without a public
    // DataTransfer constructor (e.g. jsdom).
    var store = newDict();
    return {
      dropEffect: "none",
      effectAllowed: "all",
      types: [],
      items: { add: function () {}, length: 0 },
      files: [],
      setData: function (k, v) { store[strOf(k)] = strOf(v); },
      getData: function (k) { return store[strOf(k)] || ""; },
      clearData: function (k) {
        if (k === undefined) store = {};
        else delete store[strOf(k)];
      },
    };
  }

  function makeDragEvent(type, opts) {
    if (NAT.DragEvent) return new NAT.DragEvent(type, opts);
    var ev = new NAT.MouseEvent(type, opts);
    try {
      nativeCall(NAT.defineProperty, undefined, ev, "dataTransfer", {
        value: opts.dataTransfer, configurable: true,
      });
    } catch (e) {}
    return ev;
  }

  // Convert a TOP-viewport coordinate to `doc`'s local viewport coordinate.
  function localPointInDoc(doc, topX, topY) {
    var lx = topX;
    var ly = topY;
    var win = doc && doc.defaultView;
    var guard = 0;
    while (win && win.frameElement && guard++ < 16) {
      var fr = win.frameElement;
      var r = fr.getBoundingClientRect();
      lx -= r.left + (fr.clientLeft || 0);
      ly -= r.top + (fr.clientTop || 0);
      win = fr.ownerDocument && fr.ownerDocument.defaultView;
    }
    return { x: lx, y: ly };
  }

  // Choose ONE drag path by target wiring — never run BOTH HTML5 DnD and
  // pointer/mouse sequences (components wired for both would move twice).
  // Top-viewport coordinates are converted into each target document's local
  // coordinate system before elementFromPoint / clientX dispatch.
  function drag(fromId, toId) {
    var fromIdStr = strOf(fromId);
    var from = byId(fromIdStr);
    var to = byId(toId);
    if (!from) return notFound(fromId);
    if (!to) return notFound(toId);
    if (isDisabled(from) || isDisabled(to)) {
      return { ok: false, verified: false, error: "drag source or destination is disabled" };
    }
    var vr1 = viewportRectOf(from);
    var vr2 = viewportRectOf(to);
    if (!vr1.width || !vr1.height || !vr2.width || !vr2.height) {
      return { ok: false, verified: false, error: "drag source or destination has zero size" };
    }
    var dragBaseline = captureActionBaseline(from, fromIdStr);
    lastDragRect = { left: vr1.left, top: vr1.top, width: vr1.width, height: vr1.height };
    dragBaseline.dragRect = lastDragRect;
    lastDragRect = { left: vr1.left, top: vr1.top, width: vr1.width, height: vr1.height };

    var immediateVerified = function () {
      if (location.href !== lastActionUrl || !from.isConnected) return true;
      var now = viewportRectOf(from);
      return Math.abs(now.left - lastDragRect.left) > 1 || Math.abs(now.top - lastDragRect.top) > 1;
    };

    function runPointer() {
      var x1 = vr1.left + vr1.width / 2;
      var y1 = vr1.top + vr1.height / 2;
      var x2 = vr2.left + vr2.width / 2;
      var y2 = vr2.top + vr2.height / 2;
      var dispatched = 0;
      try {
        var pOpts = function (doc, tx, ty, buttons) {
          var lp = localPointInDoc(doc, tx, ty);
          return {
            bubbles: true, cancelable: true, clientX: lp.x, clientY: lp.y,
            pointerId: 1, isPrimary: true, button: 0, buttons: buttons,
            pointerType: "mouse", view: doc.defaultView,
          };
        };
        var fromDoc = from.ownerDocument;
        var toDoc = to.ownerDocument;
        if (NAT.PointerEvent) {
          dispatched++; from.dispatchEvent(new NAT.PointerEvent("pointerdown", pOpts(fromDoc, x1, y1, 1)));
        }
        dispatched++; from.dispatchEvent(new NAT.MouseEvent("mousedown", pOpts(fromDoc, x1, y1, 1)));
        for (var i = 1; i <= 5; i++) {
          var x = x1 + ((x2 - x1) * i) / 5;
          var y = y1 + ((y2 - y1) * i) / 5;
          var over = null;
          try { over = elementFromPointDeep(document, x, y, 0); } catch (e) { over = null; }
          over = over || to;
          var overDoc = over.ownerDocument || toDoc;
          if (NAT.PointerEvent) {
            dispatched++; over.dispatchEvent(new NAT.PointerEvent("pointermove", pOpts(overDoc, x, y, 1)));
          }
          dispatched++; over.dispatchEvent(new NAT.MouseEvent("mousemove", pOpts(overDoc, x, y, 1)));
        }
        if (NAT.PointerEvent) {
          dispatched++; to.dispatchEvent(new NAT.PointerEvent("pointerup", pOpts(toDoc, x2, y2, 0)));
        }
        dispatched++; to.dispatchEvent(new NAT.MouseEvent("mouseup", pOpts(toDoc, x2, y2, 0)));
        return { ok: true, path: "pointer", dispatched: dispatched, verified: immediateVerified() };
      } catch (e) {
        return {
          ok: false, path: "pointer", dispatched: dispatched, verified: false,
          error: "pointer drag sequence failed: " + errText(e),
        };
      }
    }

    var html5Wired = from.draggable === true || attrValue(from, "draggable") === "true" ||
      typeof from.ondragstart === "function";
    if (!html5Wired) return runPointer();

    var dispatchedH = 0;
    try {
      var dt = makeDataTransfer();
      var dOpts = function (doc, tx, ty) {
        var lp = localPointInDoc(doc, tx, ty);
        return {
          bubbles: true, cancelable: true, dataTransfer: dt,
          clientX: lp.x, clientY: lp.y, view: doc.defaultView,
        };
      };
      var fromDocH = from.ownerDocument;
      var toDocH = to.ownerDocument;
      dispatchedH++; from.dispatchEvent(makeDragEvent("dragstart", dOpts(fromDocH, vr1.left + vr1.width / 2, vr1.top + vr1.height / 2)));
      dispatchedH++; to.dispatchEvent(makeDragEvent("dragenter", dOpts(toDocH, vr2.left + vr2.width / 2, vr2.top + vr2.height / 2)));
      dispatchedH++; to.dispatchEvent(makeDragEvent("dragover", dOpts(toDocH, vr2.left + vr2.width / 2, vr2.top + vr2.height / 2)));
      dispatchedH++; to.dispatchEvent(makeDragEvent("drop", dOpts(toDocH, vr2.left + vr2.width / 2, vr2.top + vr2.height / 2)));
      dispatchedH++; from.dispatchEvent(makeDragEvent("dragend", dOpts(fromDocH, vr2.left + vr2.width / 2, vr2.top + vr2.height / 2)));
      return { ok: true, path: "html5-dnd", dispatched: dispatchedH, verified: immediateVerified() };
    } catch (e) {
      // If construction threw BEFORE any event dispatched, no DnD listener
      // observed anything — a single pointer fallback cannot double-execute.
      if (dispatchedH === 0) return runPointer();
      return {
        ok: false, path: "html5-dnd", dispatched: dispatchedH, verified: false,
        error: "HTML5 drag sequence failed after events were dispatched (not retried via pointer): " + errText(e),
      };
    }
  }

  // --- linkage mode (Page ↔ AI) ----------------------------------------------

  var linkageEnabled = false;
  var linkageBubble = null; // shadow host element
  // The bubble's shadow root. It is a CLOSED root — `host.shadowRoot` is null
  // for every script, this one included — so the only way back to the bubble
  // is this reference.
  var linkageShadow = null;
  var linkageTimer = null;

  function createBubble() {
    if (linkageBubble) return linkageBubble;
    var host = document.createElement("div");
    host.id = "xbr-linkage-host";
    host.style.cssText = "all:initial;position:absolute;z-index:2147483647;pointer-events:none;";
    var shadow = host.attachShadow({ mode: "closed" });
    var style = document.createElement("style");
    style.textContent =
      ":host{all:initial}" +
      ".xbr-bubble{position:absolute;pointer-events:auto;display:none;align-items:center;gap:6px;" +
      "background:#1a1a2e;color:#e0e0e0;border:1px solid #3a3a5c;border-radius:8px;" +
      "padding:6px 12px;font:13px/1.4 system-ui,-apple-system,sans-serif;" +
      "box-shadow:0 4px 16px rgba(0,0,0,.35);cursor:pointer;user-select:none;white-space:nowrap;" +
      "transition:opacity .15s,transform .15s;opacity:0;transform:translateY(4px)}" +
      ".xbr-bubble.show{display:flex;opacity:1;transform:translateY(0)}" +
      ".xbr-bubble:hover{background:#252545;border-color:#5a5a8c}" +
      ".xbr-bubble .icon{font-size:15px}" +
      ".xbr-bubble .txt{font-size:12px;font-weight:500}";
    var btn = document.createElement("div");
    btn.className = "xbr-bubble";
    btn.innerHTML = '<span class="icon">🤖</span><span class="txt">问 AI</span>';
    btn.addEventListener("mousedown", function (e) {
      e.preventDefault();
      e.stopPropagation();
    });
    btn.addEventListener("click", function (e) {
      e.preventDefault();
      e.stopPropagation();
      var sel = window.getSelection();
      var text = sel ? sel.toString().trim() : "";
      if (text) {
        send("ask-ai", {
          text: text.slice(0, 5000),
          url: location.href,
          title: document.title || "",
        });
      }
      hideBubble();
    });
    shadow.appendChild(style);
    shadow.appendChild(btn);
    (document.body || document.documentElement).appendChild(host);
    linkageBubble = host;
    linkageShadow = shadow;
    return host;
  }

  function showBubble(x, y) {
    var host = createBubble();
    var btn = linkageShadow.querySelector(".xbr-bubble");
    host.style.left = x + "px";
    host.style.top = y + "px";
    btn.classList.add("show");
    // Auto-hide after 4s
    clearTimeout(linkageTimer);
    linkageTimer = setTimeout(hideBubble, 4000);
  }

  function hideBubble() {
    clearTimeout(linkageTimer);
    if (linkageShadow) {
      var btn = linkageShadow.querySelector(".xbr-bubble");
      if (btn) btn.classList.remove("show");
    }
  }

  function onSelectionMouseUp(e) {
    if (!linkageEnabled) return;
    // Ignore clicks on the bubble itself
    if (linkageBubble && linkageBubble.contains(e.target)) return;
    setTimeout(function () {
      var sel = window.getSelection();
      if (!sel || sel.isCollapsed) { hideBubble(); return; }
      var text = sel.toString().trim();
      if (!text || text.length < 2) { hideBubble(); return; }
      var range = sel.getRangeAt(0);
      var rect = range.getBoundingClientRect();
      var sc = rawWindowScroll();
      var sx = sc.sx;
      var sy = sc.sy;
      // Position bubble above the selection, centered horizontally
      var bx = rect.left + sx + rect.width / 2 - 40;
      var by = rect.top + sy - 42;
      if (by < sy + 4) by = rect.bottom + sy + 8; // flip below if no room above
      showBubble(Math.max(4, bx), by);
    }, 10);
  }

  function onLinkageDocClick(e) {
    if (!linkageEnabled) return;
    if (linkageBubble && !linkageBubble.contains(e.target)) {
      // Small delay to let mouseup handle selection first
      setTimeout(function () {
        var sel = window.getSelection();
        if (!sel || sel.isCollapsed) hideBubble();
      }, 150);
    }
  }

  function enableLinkage() {
    if (linkageEnabled) return;
    linkageEnabled = true;
    document.addEventListener("mouseup", onSelectionMouseUp, true);
    document.addEventListener("mousedown", onLinkageDocClick, true);
  }

  function disableLinkage() {
    if (!linkageEnabled) {
      hideBubble();
      return;
    }
    linkageEnabled = false;
    hideBubble();
    document.removeEventListener("mouseup", onSelectionMouseUp, true);
    document.removeEventListener("mousedown", onLinkageDocClick, true);
    if (linkageBubble && linkageBubble.parentNode) {
      linkageBubble.parentNode.removeChild(linkageBubble);
      linkageBubble = null;
      linkageShadow = null;
    }
    // NOT `allowEarly`: the engine sends this to every tab when linkage is
    // switched off, and a pseudo-navigation before `load` drops that load
    // event (see `send`). Pre-load the report is simply dropped — the
    // load-time report carries the same `linkageOn` flag.
    try { reportMeta(); } catch (e) {}
  }

  // --- automation mode & observability ----------------------------------------
  //
  // While an agent run (or an external MCP client) is driving the browser, Rust
  // flips the page into "automation mode" via setAutomation(true). Only then do
  // we install console / network / dialog capture wrappers — ordinary human
  // browsing is never slowed or altered. Buffers are page-local (the script
  // re-runs on every top-level navigation) and live-bounded; Rust re-applies
  // automation after each navigation.

  // Whether capture is currently installed. Rust REPLAYS the state it wants
  // (`apply_automation` evals setAutomation(true) on every mode change AND on
  // every meta report while a run is active, then a single false when the last
  // source ends) instead of sending deltas, so this must be a boolean: a depth
  // counter drifted upward on each replay and one `false` never brought it back
  // to 0 — console/network/dialog capture, the change observer and the
  // highlights then stayed installed for the lifetime of the document (the
  // user's alert() swallowed, confirm() answered false).
  var automationOn = false;
  var consoleBuffer = [];
  var networkBuffer = [];
  var dialogBuffer = [];
  var dialogResponses = { confirm: false, prompt: null };
  var CONSOLE_CAP = 200;
  var NET_CAP = 300;
  var DIALOG_CAP = 50;

  var consoleInstalled = false;
  var consoleOrig = {};
  var consoleErrorHandler = null;
  var consoleRejectionHandler = null;
  var networkInstalled = false;
  // Generation token invalidating callbacks of wrappers already uninstalled,
  // and refcount of in-flight waitForNetworkIdle leases keeping network capture.
  var networkCaptureGen = 0;
  var networkIdleLeases = 0;
  var networkIdleByKey = new NAT.Map();
  // In-flight request count + timestamp of the last completion. waitForNetworkIdle
  // polls these to decide when the page's network activity has settled.
  var pendingRequests = 0;
  var lastNetworkTime = 0;
  // Response-body clones still being read (fetch responses start their body
  // stream lazily; the request itself already finished, so this keeps
  // waitForNetworkIdle from declaring idle mid-download).
  var pendingBodies = 0;
  // Request id counter (v9): every buffered request gets a stable "n<number>"
  // id so get_request_detail(rid) can return the full record incl. bodies.
  var netCounter = 0;
  var BODY_CAP = 32768;
  var fetchOrig = null;
  var xhrOpenOrig = null;
  var xhrSendOrig = null;
  var perfObs = null;
  var dialogsInstalled = false;
  var dialogOrig = null;

  // Body capture helpers (v9): request bodies (strings / urlencoded / FormData
  // keys) and response bodies (text-ish content types only) are recorded so
  // the agent can debug API-driven sites without DevTools.
  function reqBodyOf(init, input) {
    try {
      var b = init && init.body;
      if (!b) return "";
      if (typeof b === "string") return b.slice(0, 8192);
      if (b instanceof URLSearchParams) return b.toString().slice(0, 8192);
      if (typeof FormData !== "undefined" && b instanceof FormData) {
        var parts = [];
        b.forEach(function (v, k) { pushOf(parts, k + "=" + (typeof v === "string" ? v : "(file)")); });
        return parts.join("&").slice(0, 8192);
      }
      return "(" + (b.constructor && b.constructor.name || "body") + ")";
    } catch (e) {
      return "";
    }
  }

  function textContentType(ct) {
    ct = (ct || "").toLowerCase();
    return (
      ct.indexOf("text/") !== -1 ||
      ct.indexOf("json") !== -1 ||
      ct.indexOf("xml") !== -1 ||
      ct.indexOf("javascript") !== -1 ||
      ct.indexOf("urlencoded") !== -1 ||
      ct === ""
    );
  }

  // Read at most `cap` characters of a cloned response, cancelling the reader
  // once the cap is reached. `resp.clone().text()` downloaded the ENTIRE body
  // first — a page fetching a huge file during automation peaked at the full
  // response size in page memory just to keep 32k of it.
  function readBodyCapped(resp, cap) {
    return new NAT.Promise(function (resolve) {
      var body = resp.body;
      if (!body || typeof body.getReader !== "function" || typeof TextDecoder === "undefined") {
        nativeCall(NAT.then, resp.text(), function (t) {
          resolve(t.length > cap ? t.slice(0, cap) + "…(truncated)" : t);
        }, function () { resolve(""); });
        return;
      }
      var reader = body.getReader();
      var decoder = new TextDecoder();
      var out = "";
      var capped = false;
      function finish() {
        try { out += decoder.decode(); } catch (e) {}
        if (out.length > cap) { out = out.slice(0, cap); capped = true; }
        resolve(capped ? out + "…(truncated)" : out);
      }
      (function pump() {
        nativeCall(NAT.then, reader.read(), function (r) {
          if (r.done) { finish(); return; }
          out += decoder.decode(r.value, { stream: true });
          if (out.length > cap) {
            capped = true;
            try { reader.cancel(); } catch (e) {}
            finish();
            return;
          }
          pump();
        }, function () { finish(); });
      })();
    });
  }

  function captureRespBody(entry, resp, gen) {
    try {
      if (gen !== networkCaptureGen) return;
      var ct = resp.headers && resp.headers.get ? resp.headers.get("content-type") || "" : "";
      if (!textContentType(ct)) return;
      // Count the body only once `clone()` succeeded and the read was really
      // started: a throw in between (a disturbed / locked body) would leave
      // the counter stuck above zero and this document never "idle" again.
      var clone = resp.clone();
      var reading = readBodyCapped(clone, BODY_CAP);
      pendingBodies++;
      function finishBody() {
        if (gen !== networkCaptureGen) return;
        pendingBodies = Math.max(0, pendingBodies - 1);
        lastNetworkTime = Date.now();
        maybeRestoreNetworkCapture();
      }
      var settled = nativeCall(NAT.then, reading, function (t) {
        entry.respBody = t;
        entry.respType = ct.split(";")[0];
      }, function () {});
      nativeCall(NAT.then, settled, finishBody, finishBody);
    } catch (e) {}
  }

  function fmtArg(a) {
    if (a === null) return "null";
    if (a === undefined) return "undefined";
    if (typeof a === "string") return a;
    if (a instanceof Error) return a.message || strOf(a);
    try { return NAT.stringify(a); } catch (e) { return strOf(a); }
  }

  function pushBuffer(buf, cap, entry) {
    pushOf(buf, entry);
    if (buf.length > cap) buf.splice(0, buf.length - cap);
  }

  function installConsoleCapture() {
    if (consoleInstalled) return;
    consoleInstalled = true;
    ["log", "info", "warn", "error", "debug"].forEach(function (level) {
      consoleOrig[level] = console[level];
      console[level] = function () {
        try { consoleOrig[level].apply(console, arguments); } catch (e) {}
        var text = "";
        for (var i = 0; i < arguments.length; i++) {
          if (i) text += " ";
          text += fmtArg(arguments[i]);
        }
        if (text.length > 500) text = text.slice(0, 497) + "...";
        pushBuffer(consoleBuffer, CONSOLE_CAP, { level: level, text: text, time: Date.now() });
      };
    });
    consoleErrorHandler = function (e) {
      pushBuffer(consoleBuffer, CONSOLE_CAP, {
        level: "error",
        text: (e.message || "script error") +
          (e.filename ? " @" + e.filename.split("/").pop() + ":" + e.lineno : ""),
        time: Date.now(),
      });
    };
    consoleRejectionHandler = function (e) {
      pushBuffer(consoleBuffer, CONSOLE_CAP, {
        level: "error",
        text: "unhandled rejection: " + fmtArg(e.reason),
        time: Date.now(),
      });
    };
    window.addEventListener("error", consoleErrorHandler);
    window.addEventListener("unhandledrejection", consoleRejectionHandler);
  }

  function restoreConsoleCapture() {
    if (!consoleInstalled) return;
    consoleInstalled = false;
    ["log", "info", "warn", "error", "debug"].forEach(function (level) {
      console[level] = consoleOrig[level];
    });
    consoleOrig = {};
    if (consoleErrorHandler) window.removeEventListener("error", consoleErrorHandler);
    if (consoleRejectionHandler) {
      window.removeEventListener("unhandledrejection", consoleRejectionHandler);
    }
    consoleErrorHandler = null;
    consoleRejectionHandler = null;
  }

  function installNetworkCapture() {
    if (networkInstalled) return;
    networkInstalled = true;
    var gen = ++networkCaptureGen;
    // Quiet window is measured from capture start when nothing has happened
    // yet — an uninitialized/stale lastNetworkTime declared idle in 1ms.
    lastNetworkTime = Date.now();
    // Keep per-install function references: restoring sets the shared
    // fetchOrig/xhr*Orig slots to null, and a page holding a reference to an
    // old wrapper must still pass through cleanly instead of calling null.
    var fetchImpl = window.fetch;
    fetchOrig = fetchImpl;
    window.fetch = function (input, init) {
      if (gen !== networkCaptureGen) return fetchImpl.apply(this, arguments);
      var start = performance.now();
      var url = typeof input === "string" ? input : (input && input.url) || strOf(input);
      var method = ((init && init.method) || (input && input.method) || "GET").toUpperCase();
      pendingRequests++;
      var p;
      try {
        p = fetchImpl.apply(this, arguments);
      } catch (e) {
        if (gen === networkCaptureGen) {
          pendingRequests = Math.max(0, pendingRequests - 1);
          maybeRestoreNetworkCapture();
        }
        throw e;
      }
      var chained = nativeCall(NAT.then, p,
        function (resp) {
          if (gen === networkCaptureGen) {
            pendingRequests = Math.max(0, pendingRequests - 1);
            lastNetworkTime = Date.now();
            var entry = {
              rid: "n" + (++netCounter),
              type: "fetch", method: method, url: url,
              status: resp.status, ok: resp.ok,
              duration: Math.round(performance.now() - start), time: Date.now(),
            };
            var rb = reqBodyOf(init, input);
            if (rb) entry.reqBody = rb;
            captureRespBody(entry, resp, gen);
            pushBuffer(networkBuffer, NET_CAP, entry);
            maybeRestoreNetworkCapture();
          }
          return resp;
        },
        function (err) {
          if (gen === networkCaptureGen) {
            pendingRequests = Math.max(0, pendingRequests - 1);
            lastNetworkTime = Date.now();
            pushBuffer(networkBuffer, NET_CAP, {
              rid: "n" + (++netCounter),
              type: "fetch", method: method, url: url,
              status: 0, ok: false, failed: true,
              error: strOf((err && err.message) || err),
              duration: Math.round(performance.now() - start), time: Date.now(),
            });
          }
          throw err;
        }
      );
      return nativeCall(NAT.then, chained,
        function (r) { maybeRestoreNetworkCapture(); return r; },
        function (e) { maybeRestoreNetworkCapture(); throw e; }
      );
    };
    // XHR: same status capture via loadend.
    var openImpl = XMLHttpRequest.prototype.open;
    var sendImpl = XMLHttpRequest.prototype.send;
    xhrOpenOrig = openImpl;
    xhrSendOrig = sendImpl;
    XMLHttpRequest.prototype.open = function (method, url) {
      if (gen === networkCaptureGen) {
        this._xbr = { method: strOf(method || "GET").toUpperCase(), url: strOf(url), start: performance.now(), body: "" };
      }
      return openImpl.apply(this, arguments);
    };
    XMLHttpRequest.prototype.send = function (body) {
      if (gen !== networkCaptureGen) return sendImpl.apply(this, arguments);
      var self = this;
      if (self._xbr && body != null) {
        var rb = typeof body === "string" ? body : strOf(body);
        self._xbr.body = rb.slice(0, 8192);
      }
      pendingRequests++;
      // The listener removes ITSELF after firing: a page reusing one XHR for
      // many requests used to accumulate one listener per send — N sends
      // pushed N entries per response and decremented pendingRequests N
      // times (clamped at 0), so waitForNetworkIdle could report idle while
      // requests were still in flight.
      function onXbrLoadEnd() {
        self.removeEventListener("loadend", onXbrLoadEnd);
        if (gen !== networkCaptureGen) return;
        pendingRequests = Math.max(0, pendingRequests - 1);
        lastNetworkTime = Date.now();
        var m = self._xbr || {};
        var entry = {
          rid: "n" + (++netCounter),
          type: "xhr", method: m.method || "GET", url: m.url || "",
          status: self.status, ok: self.status >= 200 && self.status < 300,
          failed: self.status === 0,
          duration: Math.round(performance.now() - (m.start || performance.now())),
          time: Date.now(),
        };
        if (m.body) entry.reqBody = m.body;
        try {
          var ct = (self.getResponseHeader("content-type") || "").toLowerCase();
          if (textContentType(ct) && self.responseType !== "blob" && self.responseText) {
            var t = self.responseText;
            entry.respBody = t.length > BODY_CAP ? t.slice(0, BODY_CAP) + "…(truncated)" : t;
            entry.respType = ct.split(";")[0];
          }
        } catch (e) {}
        pushBuffer(networkBuffer, NET_CAP, entry);
        maybeRestoreNetworkCapture();
      }
      self.addEventListener("loadend", onXbrLoadEnd);
      try {
        return sendImpl.apply(this, arguments);
      } catch (e) {
        if (gen === networkCaptureGen) {
          pendingRequests = Math.max(0, pendingRequests - 1);
          self.removeEventListener("loadend", onXbrLoadEnd);
          maybeRestoreNetworkCapture();
        } else {
          self.removeEventListener("loadend", onXbrLoadEnd);
        }
        throw e;
      }
    };
    // Resource Timing covers everything else (img/css/script...). No HTTP
    // status for those — duration/size are the signal.
    if (typeof PerformanceObserver !== "undefined") {
      try {
        var obs = new PerformanceObserver(function (list) {
          if (gen !== networkCaptureGen) return;
          var entries = list.getEntries();
          for (var i = 0; i < entries.length; i++) {
            var e = entries[i];
            if (e.initiatorType === "fetch" || e.initiatorType === "xmlhttprequest") continue;
            pushBuffer(networkBuffer, NET_CAP, {
              // Same id space as the fetch/XHR entries: without a `rid` the
              // model can see a request in the list but get_request_detail
              // answers `found:false` for it, with nothing to discover why.
              rid: "n" + (++netCounter),
              type: e.initiatorType || "resource", method: "GET", url: e.name,
              status: 0, ok: true,
              duration: Math.round(e.duration), transferSize: e.transferSize || 0,
              time: Date.now(),
            });
            // Resources complete here (fetch/xhr are covered by their
            // wrappers) — refresh the idle clock so waitForNetworkIdle sees it.
            lastNetworkTime = Date.now();
          }
        });
        perfObs = obs;
        obs.observe({ entryTypes: ["resource"] });
      } catch (e) {
        perfObs = null;
      }
    }
  }

  function maybeRestoreNetworkCapture() {
    if (networkIdleLeases === 0 && !automationOn && pendingRequests + pendingBodies === 0) {
      restoreNetworkCapture();
    }
  }

  function restoreNetworkCapture() {
    if (networkIdleLeases > 0) return;
    // Requests counted by current wrappers are still in flight (e.g. a lease
    // timed out mid-download). KEEP wrappers and counters until they finish:
    // uninstalling now would make the next lease blind to them and report idle
    // while they are still downloading. Their completion calls maybeRestore.
    if (pendingRequests + pendingBodies > 0) return;
    if (!networkInstalled) return;
    networkInstalled = false;
    // Invalidate callbacks FIRST. Counters are zero here, so no outstanding
    // counted callbacks can later decrement a future generation's counters.
    networkCaptureGen++;
    if (fetchOrig) window.fetch = fetchOrig;
    if (xhrOpenOrig) XMLHttpRequest.prototype.open = xhrOpenOrig;
    if (xhrSendOrig) XMLHttpRequest.prototype.send = xhrSendOrig;
    fetchOrig = null;
    xhrOpenOrig = null;
    xhrSendOrig = null;
    pendingRequests = 0;
    pendingBodies = 0;
    lastNetworkTime = Date.now();
    if (perfObs) {
      try { perfObs.disconnect(); } catch (e) {}
      perfObs = null;
    }
  }

  // Intercept JS dialogs so automation never blocks on a native alert/confirm
  // popup: record the message, reply with the configured default (confirm →
  // false, prompt → null). setDialogResponse changes future replies.
  function installDialogCapture() {
    if (dialogsInstalled) return;
    dialogsInstalled = true;
    dialogOrig = { alert: window.alert, confirm: window.confirm, prompt: window.prompt };
    window.alert = function (msg) {
      pushBuffer(dialogBuffer, DIALOG_CAP, { type: "alert", message: strOf(msg), time: Date.now() });
    };
    window.confirm = function (msg) {
      pushBuffer(dialogBuffer, DIALOG_CAP, {
        type: "confirm", message: strOf(msg), time: Date.now(),
        response: dialogResponses.confirm,
      });
      return dialogResponses.confirm;
    };
    window.prompt = function (msg, def) {
      pushBuffer(dialogBuffer, DIALOG_CAP, {
        type: "prompt", message: strOf(msg), time: Date.now(),
        response: dialogResponses.prompt,
      });
      return dialogResponses.prompt;
    };
  }

  function restoreDialogCapture() {
    if (!dialogsInstalled || !dialogOrig) return;
    window.alert = dialogOrig.alert;
    window.confirm = dialogOrig.confirm;
    window.prompt = dialogOrig.prompt;
    dialogOrig = null;
    dialogsInstalled = false;
  }

  function setAutomation(on) {
    on = !!on;
    var changed = false;
    if (on && !automationOn) {
      automationOn = true;
      changed = true;
      installConsoleCapture();
      installNetworkCapture();
      installDialogCapture();
      installChangeTracker();
    } else if (!on && automationOn) {
      automationOn = false;
      changed = true;
      restoreConsoleCapture();
      restoreNetworkCapture();
      restoreDialogCapture();
      uninstallChangeTracker();
      clearHighlights();
    }
    // Report BOTH directions so Rust can reconcile its cached `automationOn`
    // flag when page script calls this public method behind the engine's back
    // (R-038). NOT `allowEarly`: pre-load pseudo-navigation drops window.load;
    // the load-time report carries the same `automationOn` field (wire name
    // matches Rust navigation.rs `flag("automationOn")`).
    if (changed) {
      try { reportMeta(); } catch (e) {}
    }
    return { automation: automationOn, buffered: consoleBuffer.length + networkBuffer.length + dialogBuffer.length };
  }

  // Most recent `limit` console messages, optionally filtered by level.
  function getConsoleMessages(opts) {
    opts = opts || {};
    var level = opts.level ? strOf(opts.level).toLowerCase() : "";
    var limit = Math.max(1, opts.limit || 50);
    var out = [];
    for (var i = consoleBuffer.length - 1; i >= 0 && out.length < limit; i--) {
      var m = consoleBuffer[i];
      if (level && m.level !== level) continue;
      out.unshift(m);
    }
    return { count: out.length, messages: out };
  }

  // Most recent `limit` network requests, optionally filtered by URL
  // substring, an exact HTTP status (`status`), or failures (`failed: true`).
  //
  // The documented "0 = failed/unfinished" filter is NOT `status: 0`: every
  // engine caller that has no status to filter by sends a literal 0 as well,
  // and Resource Timing entries (img/css/script — no HTTP status is exposed
  // for those) are recorded with status 0 while being perfectly fine. The
  // failure filter therefore travels as `failed: true` and matches the flag
  // the fetch/XHR wrappers set on a request that actually errored.
  function getNetworkRequests(opts) {
    opts = opts || {};
    var url = opts.url ? strOf(opts.url).toLowerCase() : "";
    var status = opts.status ? Number(opts.status) : 0;
    var failed = opts.failed === true;
    var limit = Math.max(1, opts.limit || 50);
    var out = [];
    for (var i = networkBuffer.length - 1; i >= 0 && out.length < limit; i--) {
      var n = networkBuffer[i];
      if (url && n.url.toLowerCase().indexOf(url) === -1) continue;
      if (status && n.status !== status) continue;
      if (failed && !n.failed) continue;
      out.unshift(n);
    }
    return { count: out.length, requests: out };
  }

  // Full record (incl. captured request/response bodies, when the content
  // type was text-ish) for one buffered request id ("n17" from
  // getNetworkRequests / get_state).
  function getRequestDetail(rid) {
    rid = strOf(rid || "");
    for (var i = networkBuffer.length - 1; i >= 0; i--) {
      if (networkBuffer[i].rid === rid) {
        return { found: true, request: networkBuffer[i] };
      }
    }
    return { found: false, error: "no request with id " + rid + " in the buffer" };
  }

  function getDialogs() {
    return { count: dialogBuffer.length, dialogs: dialogBuffer.slice() };
  }

  function setDialogResponse(type, value) {
    if (type === "confirm" || type === "prompt") {
      dialogResponses[type] = value;
      return { ok: true, type: type, response: value };
    }
    return { ok: false, error: "unsupported dialog type: " + type + " (use confirm or prompt)" };
  }

  // --- accessibility ---------------------------------------------------------

  var ARIA_TAG_ROLES = {
    a: "link", button: "button", select: "combobox", textarea: "textbox",
    h1: "heading", h2: "heading", h3: "heading", h4: "heading", h5: "heading", h6: "heading",
    img: "img", nav: "navigation", main: "main", header: "banner", footer: "contentinfo",
    aside: "complementary", form: "form", table: "table", ul: "list", ol: "list",
    li: "listitem", dialog: "dialog", iframe: "iframe", video: "video",
    audio: "audio", progress: "progressbar", meter: "meter",
  };

  function ariaRoleOf(el) {
    var role = el.getAttribute("role");
    if (role) return role;
    var tag = el.tagName.toLowerCase();
    if (tag === "a" && !el.hasAttribute("href")) return "";
    if (tag === "input") {
      var t = (el.getAttribute("type") || "text").toLowerCase();
      if (t === "checkbox") return "checkbox";
      if (t === "radio") return "radio";
      if (t === "button" || t === "submit" || t === "reset") return "button";
      if (t === "range") return "slider";
      if (t === "hidden") return "";
      if (t === "number") return "spinbutton";
      if (t === "search") return "searchbox";
      return "textbox";
    }
    if (tag === "section" && (el.getAttribute("aria-label") || el.hasAttribute("aria-labelledby"))) {
      return "region";
    }
    return hasOwnKey(ARIA_TAG_ROLES, tag) ? ARIA_TAG_ROLES[tag] : "";
  }

  // Accessible name per the accname algorithm (simplified): aria-labelledby →
  // aria-label/title/alt → placeholder (unless ignored) → text content.
  function accessibleNameOf(el, opts) {
    opts = opts || {};
    var lb = el.getAttribute("aria-labelledby");
    if (lb) {
      var parts = lb.split(/\s+/)
        .map(function (id) {
          var n = el.ownerDocument.getElementById(id);
          return n ? (n.innerText || n.textContent || "").trim() : "";
        })
        .filter(Boolean);
      if (parts.length) return parts.join(" ").slice(0, 80);
    }
    var label =
      el.getAttribute("aria-label") ||
      el.getAttribute("title") ||
      el.getAttribute("alt") ||
      (opts.ignorePlaceholder ? "" : el.getAttribute("placeholder")) ||
      "";
    label = label.trim();
    if (label) return label.slice(0, 80);
    var text = (el.innerText || el.textContent || "").trim();
    if (text && text.length <= 80) return text;
    return "";
  }

  // Apply `fn` to the top document and every same-origin iframe document.
  function forEachSameOriginFrame(doc, fn) {
    fn(doc);
    var frames = doc.querySelectorAll("iframe");
    for (var i = 0; i < frames.length; i++) {
      var fd = null;
      try { fd = frames[i].contentDocument; } catch (e) {}
      if (fd) forEachSameOriginFrame(fd, fn);
    }
  }

  // Semantic tree the model can reason over without vision: roles + accessible
  // names (the Playwright aria-snapshot equivalent), tagged with xb ids so
  // actions can still target nodes. Depth ≤ 8, node count capped.
  function getAriaSnapshot(opts) {
    index();
    opts = opts || {};
    var maxNodes = opts.maxNodes || 400;
    var count = 0;
    var budgetExceeded = false;
    var depthLimited = false;

    // Light DOM children plus open shadow root children (L06) — plain array
    // built via native push so patched Array.prototype methods cannot interfere.
    // shadowRoot is a separate subtree (never contains its host), so no cycle.
    function lightAndShadowChildren(el) {
      var list = [];
      var kids = el.children || [];
      for (var i = 0; i < kids.length; i++) nativeCall(NAT.arrPush, list, kids[i]);
      var sr = null;
      try { sr = el.shadowRoot || null; } catch (e) { sr = null; }
      if (sr) {
        var skids = sr.children || [];
        for (var j = 0; j < skids.length; j++) nativeCall(NAT.arrPush, list, skids[j]);
      }
      return list;
    }

    function walk(el, depth, out) {
      if (count >= maxNodes) {
        budgetExceeded = true;
        return;
      }
      // Depth limit is on raw DOM nesting (generous), NOT semantic depth:
      // ordinary layout wrappers >8 divs deep used to prune real buttons from
      // the ARIA tree with truncated:false.
      if (depth > 64) {
        depthLimited = true;
        return;
      }
      var role = ariaRoleOf(el);
      var children = [];
      if (role) {
        count++;
        var node = { role: role };
        var nm = accessibleNameOf(el);
        if (nm) node.name = nm;
        if (el.getAttribute("aria-expanded") !== null) {
          node.expanded = el.getAttribute("aria-expanded") === "true";
        }
        if (el.getAttribute("aria-checked") !== null) {
          node.checked = el.getAttribute("aria-checked") === "true";
        }
        if ((el.type === "checkbox" || el.type === "radio") && el.checked !== undefined) {
          node.checked = !!el.checked;
        }
        if (role === "heading") node.level = Number(el.tagName.slice(1));
        if (el.tagName.toLowerCase() === "select" && el.selectedIndex >= 0 && el.options[el.selectedIndex]) {
          node.value = el.options[el.selectedIndex].text.trim().slice(0, 80);
        }
        // Only ids the ENGINE minted: a page can stamp `data-xb-id="7"` on its
        // own nodes, and the tree would then tell the model "this control is id
        // 7" while byId("7") resolves to a different element.
        var id = el.getAttribute(DATA_ATTR);
        if (id && mapGet(idMap, id) === el) node.xbId = id;
        if (role === "iframe") {
          // Walk the frame's document instead of the bare <iframe> node.
          var fd = null;
          try { fd = el.contentDocument; } catch (e) {}
          if (fd && fd.documentElement) {
            var docs = fd.documentElement.children || [];
            for (var i = 0; i < docs.length && count < maxNodes; i++) {
              walk(docs[i], depth + 1, children);
            }
          }
        } else if (["button", "link", "textbox", "checkbox", "radio", "img", "slider"].indexOf(role) === -1) {
          var kids = lightAndShadowChildren(el);
          for (var i = 0; i < kids.length && count < maxNodes; i++) {
            walk(kids[i], depth + 1, children);
          }
        }
        if (children.length) node.children = children;
        pushOf(out, node);
      } else {
        var all = lightAndShadowChildren(el);
        for (var i = 0; i < all.length && count < maxNodes; i++) {
          walk(all[i], depth + 1, out);
        }
      }
    }

    var tree = [];
    var root = document.documentElement;
    if (root) {
      for (var i = 0; i < root.children.length; i++) walk(root.children[i], 0, tree);
    }
    return {
      count: count,
      truncated: budgetExceeded,
      depthLimited: depthLimited,
      url: location.href,
      tree: tree,
    };
  }

  // Lightweight axe-style heuristics over the top document + same-origin
  // iframes, so the agent can flag (and then fix) common a11y problems.
  function checkAccessibility() {
    var issues = [];
    var MAX_ISSUES = 100;
    var seenDupIds = false;

    var pushIssue = function (rule, severity, el, detail) {
      if (issues.length >= MAX_ISSUES) return;
      var target = el.tagName.toLowerCase();
      if (el.id) target += "#" + el.id;
      else if (el.className && typeof el.className === "string") {
        var cls = el.className.trim().split(/\s+/).slice(0, 2).join(".");
        if (cls) target += "." + cls;
      } else {
        var txt = (el.getAttribute("aria-label") || (el.innerText || "").trim() || "").slice(0, 30);
        if (txt) target += ' "' + txt + '"';
      }
      pushOf(issues, { rule: rule, severity: severity, target: target, detail: detail });
    };

    forEachSameOriginFrame(document, function (doc) {
      // 1. Images without alt text.
      var imgs = doc.querySelectorAll("img");
      for (var i = 0; i < imgs.length; i++) {
        if (!imgs[i].hasAttribute("alt")) {
          pushIssue("image-alt", "high", imgs[i], "img is missing the alt attribute");
        }
      }
      // 2. Interactive controls without an accessible name.
      var ctrls = doc.querySelectorAll(
        'button, [role="button"], [role="tab"], [role="menuitem"], a[href], ' +
        'input:not([type="hidden"]), select, textarea'
      );
      for (var i = 0; i < ctrls.length; i++) {
        var el = ctrls[i];
        var tag = el.tagName.toLowerCase();
        var t = (el.getAttribute("type") || "").toLowerCase();
        if (tag === "input" && (t === "submit" || t === "button" || t === "reset" || t === "image")) {
          continue; // value/label text covers these
        }
        var nm = accessibleNameOf(el, { ignorePlaceholder: true });
        if (nm) continue;
        if (tag === "a" || tag === "button" || el.getAttribute("role")) {
          pushIssue("control-name", "high", el, tag + " has no accessible name (add aria-label or visible text)");
        } else {
          var labelled =
            (el.labels && el.labels.length > 0) ||
            el.hasAttribute("aria-label") ||
            el.hasAttribute("aria-labelledby");
          if (labelled) continue;
          if (el.getAttribute("placeholder")) {
            pushIssue("input-label", "low", el, "form field relies on placeholder (a placeholder is not a label)");
          } else {
            pushIssue("input-label", "high", el, "form field has no <label> or aria-label");
          }
        }
      }
      // 3. Duplicate ids (break label[for] / aria-labelledby lookups).
      if (!seenDupIds) {
        var ids = newDict();
        var dupEl = null;
        var idList = doc.querySelectorAll("[id]");
        for (var i = 0; i < idList.length; i++) {
          if (ids[idList[i].id]) { dupEl = idList[i]; break; }
          ids[idList[i].id] = true;
        }
        if (dupEl) {
          seenDupIds = true;
          pushIssue("duplicate-id", "medium", dupEl, "duplicate id '" + dupEl.id + "' — breaks label/aria-labelledby lookups");
        }
      }
      // 4. aria-hidden containers hiding focusable content.
      var hidden = doc.querySelectorAll('[aria-hidden="true"]');
      for (var i = 0; i < hidden.length && issues.length < MAX_ISSUES; i++) {
        if (hidden[i].querySelector('a[href], button, input, select, textarea, [tabindex]')) {
          pushIssue("aria-hidden-focusable", "high", hidden[i], "aria-hidden container holds focusable elements");
        }
      }
    });

    return { count: issues.length, issues: issues, url: location.href };
  }

  // --- extra interactions (v7) -----------------------------------------------

  // Double-click an indexed element (select a word, open folders, toggle
  // media). Synthetic event sequence with detail 1 → 2. Note: like click(),
  // this does not trigger default link navigation for <a> targets.
  function doubleClick(id) {
    var el = byId(id);
    if (!el) return notFound(id);
    scrollIntoViewDeep(el);
    var check = checkInteractable(el, id);
    if (!check.ok) return check;
    var r = el.getBoundingClientRect();
    var cx = r.left + r.width / 2;
    var cy = r.top + r.height / 2;
    var doc = el.ownerDocument;
    // Snapshot URL/DOM/native state before the sequence (see clickProbe).
    captureActionBaseline(el, id);
    function fire(type, detail, buttons) {
      var opts = {
        bubbles: true,
        cancelable: true,
        clientX: cx,
        clientY: cy,
        button: 0,
        buttons: buttons,
        detail: detail,
        view: doc.defaultView,
      };
      if (type.indexOf("pointer") === 0) {
        opts.pointerId = 1;
        opts.isPrimary = true;
        opts.pointerType = "mouse";
        try { el.dispatchEvent(new NAT.PointerEvent(type, opts)); } catch (e) {}
      } else {
        try { el.dispatchEvent(new NAT.MouseEvent(type, opts)); } catch (e) {}
      }
    }
    fire("pointerdown", 1, 1); fire("mousedown", 1, 1);
    fire("pointerup", 1, 0); fire("mouseup", 1, 0);
    fire("pointerdown", 2, 1); fire("mousedown", 2, 1);
    fire("pointerup", 2, 0); fire("mouseup", 2, 0);
    try {
      el.dispatchEvent(new NAT.MouseEvent("dblclick", {
        bubbles: true, cancelable: true, clientX: cx, clientY: cy,
        button: 0, detail: 2, view: doc.defaultView,
      }));
    } catch (e) {}
    // Keep default behaviors (link navigation, folder open) that bare
    // dispatchEvent can't trigger — two real .click()s like the browser does
    // for a genuine double click. The engine escalates to OS-level input via
    // its effect probe when even this has no observable effect.
    // These two are the ONLY clicks: dispatching two synthetic `click`s as well
    // made it four, so a toggle / counter control (dropdown, like counter,
    // "click again to cancel") flipped twice and netted out to nothing.
    try { el.click(); } catch (e) {}
    try { el.click(); } catch (e) {}
    return { ok: true };
  }

  // Move keyboard focus to an indexed element (reveal focus styles, prepare
  // for typing) without clicking it.
  function focusElement(id) {
    var el = byId(id);
    if (!el) return notFound(id);
    lastActionUrl = location.href;
    scrollIntoViewDeep(el);
    if (isDisabled(el)) {
      return { ok: false, error: "element " + id + " is disabled" };
    }
    try { el.focus({ preventScroll: true }); } catch (e) {
      try { el.focus(); } catch (e2) {}
    }
    var focused = isElementFocused(el);
    if (!focused) {
      return {
        ok: false,
        focused: false,
        focusTarget: true,
        error: "element " + id + " could not receive focus (not focusable or focus was moved)",
      };
    }
    return { ok: true, focused: true, focusTarget: true };
  }

  // --- engine-side wait slots ------------------------------------------------
  //
  // The engine cannot await a Promise through `ExecuteScript`, so it arms a
  // wait (`waitForSelector`, `waitForLoad`, `findElement`, …) by routing the
  // promise's outcome into a slot of THIS store and polling `getSlot` until
  // it is set. The store is closure state, NOT a property bag on the exported
  // object: that object is frozen (and defined non-writable on `window`)
  // below, so the former `window.__xbr[slot] = value` silently did nothing
  // and every wait polled an undefined property until it timed out.
  // Closure state is per document like the rest of the bridge — a navigation
  // drops it, which is the very signal the engine reads off `docId`: the
  // wait it armed belongs to a document that is gone.
  var slots = Object.create(null);
  // Per-slot waiter cancelers (R-041): Rust's clearSlot (Stop / timeout / normal
  // settle cleanup) and explicit cancelSlot both invoke every registered
  // canceler before deleting the slot. `setSlot(name, null)` also records a
  // one-microtask pending arm token so the legacy
  // `(setSlot(s, null), promiseExpr.then(...))` form binds its cancellable
  // promise to `s` synchronously without needing a new outer API.
  var slotCancelers = newDict(); // key -> Array<() => void>
  var slotGenerations = newDict(); // key -> integer generation
  var pendingSlotToken = null;
  var currentArmSlotKey = null;

  // Identifies this document's bridge instance (fresh on every injection).
  var docId =
    Date.now().toString(36) + "-" + Math.random().toString(36).slice(2, 10);

  function bumpSlotGeneration(key) {
    var next = (hasOwnKey(slotGenerations, key) ? slotGenerations[key] : 0) + 1;
    slotGenerations[key] = next;
    return next;
  }

  function detachSlotCanceler(key, fn) {
    if (!hasOwnKey(slotCancelers, key)) return;
    var list = slotCancelers[key];
    for (var i = list.length - 1; i >= 0; i--) {
      if (list[i] === fn) nativeCall(NAT.arrSplice, list, i, 1);
    }
    if (!list.length) delete slotCancelers[key];
  }

  function runSlotCancelers(key) {
    if (!hasOwnKey(slotCancelers, key)) return 0;
    var list = slotCancelers[key];
    delete slotCancelers[key];
    var count = 0;
    for (var i = 0; i < list.length; i++) {
      count++;
      try { list[i](); } catch (e) {}
    }
    return count;
  }

  function activeRegistrationSlotKey() {
    if (currentArmSlotKey !== null) return currentArmSlotKey;
    if (pendingSlotToken) {
      var key = pendingSlotToken.key;
      pendingSlotToken = null; // one promise per null sentinel
      return key;
    }
    return null;
  }

  // Generic cancellable Promise wrapper shared by all long-running wait
  // primitives. `body(resolve, reject)` returns a zero-arg cancel function that
  // cleans up its own resources (timers, observers, listeners, scroll loop) and
  // settles the promise. Returned promises also expose non-enumerable
  // `.cancel()` for direct JS callers, and auto-register with the surrounding
  // armSlot / setSlot(name, null) context.
  function cancellablePromise(body) {
    var canceler = null;
    var settled = false;
    var canceling = false;
    var slotKey = activeRegistrationSlotKey();
    function detach() {
      if (slotKey !== null && canceler) detachSlotCanceler(slotKey, cancel);
    }
    function cancel() {
      if (settled || canceling) return;
      canceling = true;
      try {
        if (canceler) canceler();
      } catch (e) {} finally {
        canceling = false;
      }
    }
    var p = new NAT.Promise(function (resolve, reject) {
      function resolveOnce(v) {
        if (settled) return;
        settled = true;
        detach();
        resolve(v);
      }
      function rejectOnce(e) {
        if (settled) return;
        settled = true;
        detach();
        reject(e);
      }
      var c = body(resolveOnce, rejectOnce);
      if (typeof c === "function") canceler = c;
    });
    if (settled) canceler = null;
    if (slotKey !== null && canceler) {
      if (!hasOwnKey(slotCancelers, slotKey)) slotCancelers[slotKey] = [];
      pushOf(slotCancelers[slotKey], cancel);
    }
    try {
      nativeCall(NAT.defineProperty, undefined, p, "cancel", {
        value: cancel, enumerable: false, configurable: true, writable: true,
      });
    } catch (e) {
      try { p.cancel = cancel; } catch (e2) {}
    }
    return p;
  }

  function setSlot(name, value) {
    var key = strOf(name);
    if (value === null) {
      // Re-arming / resetting an occupied slot retires the previous waiter.
      runSlotCancelers(key);
      bumpSlotGeneration(key);
    }
    // Slots are created with the initial null sentinel by armSlot;
    // a later write must find the key still present. Otherwise a promise that
    // resolves AFTER the engine cleared the slot on timeout/cancel cannot
    // resurrect it and leak an unread entry for the document's lifetime.
    if (!nativeCall(NAT.hasOwn, slots, key)) {
      if (value !== null) return;
      slots[key] = null;
    } else {
      slots[key] = value;
    }
    if (value === null) {
      var token = { key: key };
      pendingSlotToken = token;
      try {
        var resolved = nativeCall(NAT.resolve, NAT.Promise);
        nativeCall(NAT.then, resolved, function () {
          if (pendingSlotToken === token) pendingSlotToken = null;
        });
      } catch (e) {}
    }
  }

  function getSlot(name) {
    return slots[strOf(name)];
  }

  // Explicit general cancellation entry point: invokes waiter cancelers and
  // drops the slot. Returns whether any live waiter was cancelled.
  function cancelSlot(name) {
    var key = strOf(name);
    bumpSlotGeneration(key);
    var count = runSlotCancelers(key);
    delete slots[key];
    return { cancelled: count > 0 };
  }

  function clearSlot(name) {
    cancelSlot(name);
  }

  // Marker ring for eval_webview / eval_user_code. Lives ONLY in this closure:
  // window.__xbrEvalRan (if a page writes to it) is never read, and ring
  // operations use init-time snapshots of Array methods via nativeCall so
  // patched Array.prototype.{push,splice,indexOf,concat,slice} or a replaced
  // global Array/Array.isArray cannot forge "already ran" or hide a ran script.
  var evalMarkers = [];
  var EVAL_MARKER_CAP = 64;

  function markEval(marker) {
    var key = strOf(marker);
    nativeCall(NAT.arrPush, evalMarkers, key);
    if (evalMarkers.length > EVAL_MARKER_CAP) {
      nativeCall(NAT.arrSplice, evalMarkers, 0, evalMarkers.length - EVAL_MARKER_CAP);
    }
    return true;
  }

  function hasEvalMarker(marker) {
    return nativeCall(NAT.arrIndexOf, evalMarkers, strOf(marker)) !== -1;
  }

  // Arm an async wait/action slot and settle it into the closure store.
  // `promiseOrFactory` may be a zero-arg factory (preferred: Rust passes
  // `function(){ return (promiseExpr); }` so even a synchronous throw lands in
  // the slot as an error) or an already-created promise/thenable. Attachment
  // uses ONLY the snapshotted Promise.prototype.then via nativeCall — never
  // global `Promise` lexical lookup, never `promise.then`, never `.catch`:
  // overriding window.Promise, Promise.prototype.then, or the promise
  // instance's own `then` property cannot forge the outcome.
  function armSlot(name, promiseOrFactory) {
    var key = strOf(name);
    setSlot(key, null);
    var gen = slotGenerations[key];
    var ownToken = pendingSlotToken;
    function isLive() {
      return nativeCall(NAT.hasOwn, slots, key) && slotGenerations[key] === gen;
    }
    function settle(value) {
      if (!isLive()) return;
      setSlot(key, { _xbrDone: true, value: value });
    }
    function reject(error) {
      if (!isLive()) return;
      setSlot(key, { _xbrDone: true, value: { error: errText(error) } });
    }
    var p;
    var prevArmKey = currentArmSlotKey;
    currentArmSlotKey = key;
    try {
      p = typeof promiseOrFactory === "function" ? promiseOrFactory() : promiseOrFactory;
    } catch (e) {
      currentArmSlotKey = prevArmKey;
      if (pendingSlotToken === ownToken) pendingSlotToken = null;
      reject(e);
      return docId;
    }
    currentArmSlotKey = prevArmKey;
    if (pendingSlotToken === ownToken) pendingSlotToken = null;
    // External promise with its own cancel hook (not created via cancellablePromise).
    if (!hasOwnKey(slotCancelers, key) && p && typeof p.cancel === "function") {
      slotCancelers[key] = [function () { try { p.cancel(); } catch (e) {} }];
    }
    try {
      nativeCall(NAT.then, p, settle, reject);
    } catch (notNativePromise) {
      // Non-native thenable / plain value: normalize with the native Promise
      // constructor snapshot first, then attach through native then again.
      try {
        var normalized = nativeCall(NAT.resolve, NAT.Promise, p);
        nativeCall(NAT.then, normalized, settle, reject);
      } catch (e) {
        reject(e);
      }
    }
    return docId;
  }

  // --- install --------------------------------------------------------------

  var xbrBridge = {
    __installed: true,
    version: 12,
    // Engine-side wait slots and this document's bridge id (see `slots`).
    docId: docId,
    viewportMetrics: viewportMetrics,
    viewportMetricsJson: viewportMetricsJson,
    json: bridgeJson,
    errText: errText,
    markEval: markEval,
    hasEvalMarker: hasEvalMarker,
    armSlot: armSlot,
    setSlot: setSlot,
    getSlot: getSlot,
    clearSlot: clearSlot,
    cancelSlot: cancelSlot,
    reportMeta: reportMeta,
    // Tickets for the browser-shortcut reports (see `shortcutTickets`).
    armShortcuts: armShortcuts,
    armDocument: armDocument,
    index: index,
    getState: getState,
    locateElement: locateElement,
    findElement: findElement,
    dismissOverlay: dismissOverlay,
    zoomRegion: zoomRegion,
    detectObstacle: detectObstacle,
    intentSearch: intentSearch,
    click: click,
    clickProbe: clickProbe,
    actionProbe: actionProbe,
    hoverProbe: hoverProbe,
    elementCenter: elementCenter,
    fill: fill,
    typeText: typeText,
    scroll: scroll,
    scrollElement: scrollElement,
    extract: extract,
    findInPage: findInPage,
    findNext: findNext,
    clearFind: clearFind,
    // structured extraction
    extractAll: extractAll,
    extractStructured: extractStructured,
    extractTable: extractTable,
    extractLinks: extractLinks,
    // waiting
    waitForSelector: waitForSelector,
    waitForLoad: waitForLoad,
    waitForUrl: waitForUrl,
    waitForText: waitForText,
    waitForNetworkIdle: waitForNetworkIdle,
    cancelNetworkIdleWait: cancelNetworkIdleWait,
    // extra interactions
    getAttrs: getAttrs,
    selectOption: selectOption,
    pressKey: pressKey,
    keyProbe: keyProbe,
    hover: hover,
    targetInfo: targetInfo,
    elementInfoAt: elementInfoAt,
    uploadFile: uploadFile,
    drag: drag,
    // automation mode + observability (v7)
    setAutomation: setAutomation,
    getConsoleMessages: getConsoleMessages,
    getNetworkRequests: getNetworkRequests,
    getRequestDetail: getRequestDetail,
    getDialogs: getDialogs,
    setDialogResponse: setDialogResponse,
    // accessibility
    getAriaSnapshot: getAriaSnapshot,
    checkAccessibility: checkAccessibility,
    // extra interactions (v7)
    doubleClick: doubleClick,
    focusElement: focusElement,
    // visual feedback + change tracking (v8)
    highlightElement: highlightElement,
    clearHighlights: clearHighlights,
    // linkage mode
    enableLinkage: enableLinkage,
    disableLinkage: disableLinkage,
  };

  // The page runs in the SAME JS world as this injected bridge, so a page
  // script could otherwise replace or patch window.__xbr wholesale: return
  // fake page states, fake click success, fake targetInfo (bypassing the
  // dangerous-click confirmation), or a fake elementCenter — which the
  // engine converts into REAL OS click coordinates. Freeze the namespace and
  // define the global as non-writable/non-configurable so every eval hits the
  // engine's own implementation. (A page can still lie through DOM APIs, but
  // it can no longer impersonate the bridge itself.)
  try {
    nativeCall(NAT.freeze, undefined, xbrBridge);
  } catch (e) {}
  try {
    Object.defineProperty(window, "__xbr", {
      value: xbrBridge,
      writable: false,
      enumerable: false,
      configurable: false,
    });
  } catch (e) {
    // Engines that reject redefining window properties: keep the reference
    // (best effort). The __installed guard still prevents double installs.
    window.__xbr = xbrBridge;
  }

  // Passive reporting hooks. The FIRST report must wait until the document's
  // `load` event has dispatched: an xbr-internal pseudo-navigation before
  // that cancels Chromium's pending load event (see send()), breaking
  // load-event bootstraps. The setTimeout tick lets the page's own load
  // listeners run before any navigation churn starts.
  window.addEventListener(
    "load",
    function () {
      setTimeout(reportMeta, 0);
    },
    { once: true }
  );
  // Bridge installed on an already-complete document (about:blank, late
  // injection): load has already fired, report right away — the listener
  // above will never run.
  if (document.readyState === "complete") {
    setTimeout(reportMeta, 0);
  }
  // Documents that never reach `load`: the early fallback report (see
  // `scheduleEarlyMetaReport`), armed on DOMContentLoaded — or at once when
  // the bridge arrives on a document that is already past it (late
  // injection).
  if (document.readyState === "loading") {
    window.addEventListener("DOMContentLoaded", scheduleEarlyMetaReport, {
      once: true,
    });
  } else if (document.readyState !== "complete") {
    scheduleEarlyMetaReport();
  }
  // Last-resort report for a document that is unloaded without ever having
  // reported a finished load — still `loading`, or stuck past the early
  // report: the engine contributes the page's history entry from it. Nothing
  // is left to protect here (the document is going away), so the pre-load
  // guard does not apply.
  window.addEventListener("pagehide", function () {
    if (!loadReported) reportMeta({ leaving: true, allowEarly: true });
  });
  // A BFCache restore brings back this frozen document and its closure — its
  // docSeq belongs to before it was frozen, and ContentLoading may not fire.
  // Ask Rust for a fresh activation sequence; the armShortcuts reply carries
  // it and reports meta (readyState is complete, so that report is sent).
  window.addEventListener("pageshow", function (e) {
    if (e && e.persisted) send("arm", { fresh: true }, true);
  });
  // SPA route changes never fire load, and hash/fragment navigation is
  // invisible to NavigationStarting as well — report (throttled) so the
  // address bar and history follow single-page apps. Rust validates the
  // reported URL against the tab's trusted origin, so same-origin pushState
  // passes while spoofed cross-origin reports are dropped.
  var pendingMetaReport = null;
  // Same-document history segment model. Starts at the document's initial URL;
  // push/replace update it immediately, popstate infers signed traversal delta.
  // Ordered ops are replayed by Rust so push+push+back keeps forward length and
  // position exact, and pre-load dropped sends can restore the whole queue.
  var spaStack = [location.href];
  var spaIdx = 0;

  function scheduleMetaTimer() {
    if (!pendingMetaReport) {
      pendingMetaReport = setTimeout(function () {
        pendingMetaReport = null;
        reportMeta();
      }, 300);
    }
  }

  function queueHistoryOp(op) {
    if (pendingMetaOps.length < 200) pushOf(pendingMetaOps, op);
    pendingMetaEventAt = Date.now();
    scheduleMetaTimer();
  }

  function spaPush(url) {
    spaStack = spaStack.slice(0, spaIdx + 1);
    pushOf(spaStack, url);
    spaIdx = spaStack.length - 1;
  }

  window.addEventListener("popstate", function () {
    var targetUrl = location.href;
    var found = -1;
    // Nearest match to current index handles repeated URLs naturally.
    for (var step = 0; step < spaStack.length; step++) {
      var bi = spaIdx - step;
      if (bi >= 0 && spaStack[bi] === targetUrl) { found = bi; break; }
      var fi = spaIdx + step;
      if (fi < spaStack.length && spaStack[fi] === targetUrl) { found = fi; break; }
    }
    var delta;
    if (found >= 0) {
      delta = found - spaIdx;
      spaIdx = found;
    } else {
      // Entry created outside bridge tracking (e.g. native fragment entry):
      // keep model in sync and treat as moving to a new trailing entry.
      spaPush(targetUrl);
      delta = 1;
    }
    // Numeric token (including "0") is traversal, NOT push: Rust moves pos
    // without truncating len. Non-empty ops let Rust retire pending marker.
    queueHistoryOp(strOf(delta));
  });

  window.addEventListener("hashchange", function () {
    // On popstate-driven hash traversal popstate already moved spaIdx, so URLs
    // match and we don't double-push. Direct location.hash changes push an entry.
    if (location.href !== (spaStack[spaIdx] || "")) {
      spaPush(location.href);
      queueHistoryOp("push");
    } else {
      scheduleMetaTimer();
    }
  });

  // history.pushState/replaceState fire neither `load` nor `popstate`, so wrap
  // them to maintain the model and queue ordered history operations.
  try {
    var originalPushState = history.pushState;
    var originalReplaceState = history.replaceState;
    history.pushState = function () {
      var result = originalPushState.apply(this, arguments);
      spaPush(location.href);
      queueHistoryOp("push");
      return result;
    };
    history.replaceState = function () {
      var result = originalReplaceState.apply(this, arguments);
      if (spaIdx >= 0 && spaIdx < spaStack.length) spaStack[spaIdx] = location.href;
      else { spaStack = [location.href]; spaIdx = 0; }
      queueHistoryOp("replace");
      return result;
    };
  } catch (e) {}
  // --- browser shortcuts ------------------------------------------------------
  // While a page webview has focus the chrome never sees the keyboard — the
  // page is a different window. The combos that belong to the BROWSER (a real
  // browser answers them before any page script runs) are therefore taken
  // here, at capture phase, and reported through the bridge; Rust turns them
  // into the very shortcuts the chrome answers from its own keyboard.
  //
  // Zoom is deliberately NOT among them: the engine zooms natively, which
  // reaches every frame and a page that is still loading — the bridge only
  // ever reached the top document once it had finished loading.
  //
  // A report costs a ticket (see `shortcutTickets`). Without one the combo is
  // still swallowed: it belongs to the browser, not to the page.
  function comboOf(e) {
    // `code` is the PHYSICAL key, so every keyboard layout gets the same
    // shortcuts. The Windows key is not Ctrl (Win+D shows the desktop — it
    // must not bookmark the page), and AltGr is Ctrl+Alt: typing, never a
    // shortcut.
    var c = e.code;
    if (e.ctrlKey && !e.altKey && !e.metaKey) {
      if (e.shiftKey) {
        if (c === "Tab") return "ctrl+shift+tab";
        // Ctrl+Shift+T: reopen the tab that was closed last.
        return c === "KeyT" ? "ctrl+shift+t" : null;
      }
      if (c === "KeyT") return "ctrl+t";
      if (c === "KeyW") return "ctrl+w";
      if (c === "KeyL") return "ctrl+l";
      if (c === "KeyD") return "ctrl+d";
      if (c === "KeyH") return "ctrl+h";
      if (c === "KeyJ") return "ctrl+j";
      if (c === "Tab") return "ctrl+tab";
      if (c === "Comma" || e.key === ",") return "ctrl+,";
      var digit = /^Digit([1-9])$/.exec(c) || /^([1-9])$/.exec(e.key || "");
      if (digit) return "ctrl+" + digit[1];
      return null;
    }
    if (e.altKey && !e.ctrlKey && !e.shiftKey) {
      if (c === "ArrowLeft") return "alt+left";
      if (c === "ArrowRight") return "alt+right";
      if (c === "KeyD") return "alt+d";
      return null;
    }
    // F11: full screen belongs to the browser, and the engine has no F11 of
    // its own. Bare only — with a modifier it is the OS's or a driver's.
    if (c === "F11" && !e.ctrlKey && !e.altKey && !e.metaKey && !e.shiftKey) return "f11";
    return null;
  }

  // Listen on WINDOW in capture phase (R-039): window capture precedes every
  // document/target listener, so a page handler on `document` cannot swallow
  // Ctrl+T/W/L/F11 before the browser shortcut bridge sees it.
  window.addEventListener(
    "keydown",
    function (e) {
      // A keydown the page dispatched itself is not the user's keystroke,
      // and a held key must not repeat a shortcut (Ctrl+W closing tab after
      // tab).
      if (!e.isTrusted || e.repeat) return;
      var combo = comboOf(e);
      if (!combo) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      if (shortcutAt >= shortcutTickets.length) return;
      send("key", { c: combo, t: shortcutTickets[shortcutAt++] });
      // Running low: ask for the next batch before the user runs out, in a
      // LATER task so this key's pseudo-navigation commits first (M26) and
      // rapid bursts share one refill timer instead of racing location.href.
      if (shortcutTickets.length - shortcutAt <= SHORTCUT_REFILL_AT) scheduleArmRefill();
    },
    true
  );

  // --- link hover --------------------------------------------------------------
  // Where the link under the pointer would take the user, before the click.
  // Other browsers show it in a status bubble drawn over the page; the chrome
  // here cannot draw over a page (a tab is a window above the chrome), so it
  // previews the target in the address bar instead — fed by these reports.
  //
  // `mouseover` fires for every element a link contains, so what is reported
  // is a CHANGE of link: onto one, from one to another, off the last one (an
  // empty target). Only trusted events: a hover a page dispatched itself is
  // not the user's pointer.
  var hoverHref = "";

  function linkUnderPointer(e) {
    var el = e.target;
    // A text node or the document itself has no `closest`; so has an element
    // in an XML document of some kinds — nothing to show then.
    if (!el || typeof el.closest !== "function") return "";
    var a = el.closest("a[href]");
    if (!a) return "";
    // `.href` is the absolute URL the click would follow. (An SVG link keeps
    // it as an animated string: the base value is the address.)
    var href = typeof a.href === "string" ? a.href : a.href ? a.href.baseVal : "";
    // `javascript:` runs script in this page and goes nowhere — nothing to
    // show, as in every other browser.
    return /^\s*javascript:/i.test(href) ? "" : href;
  }

  function reportHover(href) {
    if (href === hoverHref) return;
    hoverHref = href;
    send("hover", { u: href });
  }

  document.addEventListener(
    "mouseover",
    function (e) {
      if (!e.isTrusted) return;
      reportHover(linkUnderPointer(e));
    },
    true
  );
  document.addEventListener(
    "mouseout",
    function (e) {
      // No relatedTarget: the pointer left this document (the window, or
      // into a frame). No mouseover follows, so the link is reported gone
      // here or it would stay in the address bar.
      if (!e.relatedTarget) reportHover("");
    },
    true
  );
  // The title and the website icon change without any navigation (a chat
  // page's unread count, a spinner icon): report when they do.
  var lastTitle = document.title;
  var lastIcon = pageIcon();
  setInterval(function () {
    var icon = pageIcon();
    if (document.title !== lastTitle || icon !== lastIcon) {
      lastTitle = document.title;
      lastIcon = icon;
      reportMeta();
    }
  }, 1500);
})();
