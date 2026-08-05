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

  var DATA_ATTR = "data-xb-id";
  // id → element map, rebuilt on every index(). Elements inside shadow roots
  // are reachable through this map even though document.querySelector can't see
  // them (a querySelector-only lookup would fail for shadow-DOM targets).
  var idMap = new Map();
  // Same-origin iframe bookkeeping: element → frame path ("" = top document,
  // "0" = first iframe, "0/2" = nested). Recorded during index() so getState()
  // and sigOf() can tell frames apart; actions reach frame elements through the
  // idMap just like shadow-DOM targets.
  var frameOf = new WeakMap();
  // Stable id bookkeeping: ids are REUSED across getState() calls when an
  // element's signature (tag+role+name+text+href+DOM path) and page position
  // match the previous round, so scrolling / re-rendering / lazy loads don't
  // reshuffle every id (which would make the model click the wrong element).
  var lastSeen = {}; // signature -> [{ id, px, py, used }]
  var idCounter = 0;
  // URL before the most recent click() — the effect probe compares against it.
  var lastClickUrl = "";
  // Upper bound on the element list sent to the model per turn (keeps prompts
  // bounded on huge pages; the cap prefers viewport-visible elements).
  var MAX_ELEMENTS = 80;
  // Selectors for "actionable" elements the agent may interact with.
  var ACTIONABLE =
    'a, button, input, textarea, select, summary, [role="button"], [role="link"], ' +
    '[role="checkbox"], [role="tab"], [role="menuitem"], [role="option"], ' +
    '[contenteditable="true"], [tabindex]';

  // --- passive reporting ----------------------------------------------------

  function label() {
    return window.__xbrLabel || "unknown";
  }

  function send(kind, payload) {
    try {
      var data = encodeURIComponent(JSON.stringify(payload));
      var url =
        "xbr-internal://" + kind + "?l=" + encodeURIComponent(label()) + "&d=" + data;
      window.location.href = url;
    } catch (e) {
      /* best-effort */
    }
  }

  function reportMeta() {
    send("meta", {
      title: document.title || "",
      url: location.href,
      loading: document.readyState === "loading",
    });
  }

  // --- helpers --------------------------------------------------------------

  function visible(el) {
    if (!el || !el.isConnected) return false;
    var rs = el.getBoundingClientRect();
    if (rs.width === 0 || rs.height === 0) return false;
    var w = el.ownerDocument.defaultView;
    var style = w.getComputedStyle(el);
    if (
      style.display === "none" ||
      style.visibility === "hidden" ||
      style.opacity === "0"
    )
      return false;
    // Hidden containers hide their children too (the element's own computed
    // style doesn't reveal an ancestor's display:none / visibility:hidden).
    var p = el.parentElement;
    while (p && p !== el.ownerDocument.documentElement) {
      var ps = w.getComputedStyle(p);
      if (ps.display === "none" || ps.visibility === "hidden") return false;
      p = p.parentElement;
    }
    // Inside a same-origin iframe the element's own frame-local rect can look
    // fine while the iframe itself is display:none or off-screen — check the
    // frame chain too.
    var fr = w.frameElement;
    while (fr) {
      var frs = fr.getBoundingClientRect();
      if (frs.width === 0 || frs.height === 0) return false;
      fr = fr.ownerDocument.defaultView.frameElement;
    }
    return true;
  }

  function textOf(el) {
    var t = (el.innerText || el.textContent || "").trim();
    if (t.length > 80) t = t.slice(0, 77) + "...";
    return t;
  }

  // A short human label for an element, preferring aria/name attributes.
  function nameOf(el) {
    return (
      el.getAttribute("aria-label") ||
      el.getAttribute("title") ||
      el.getAttribute("placeholder") ||
      el.getAttribute("alt") ||
      ""
    ).trim();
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
      if (el.hasAttribute("disabled") || el.getAttribute("aria-hidden") === "true")
        continue;
      var isFileInput = el.tagName === "INPUT" && el.type === "file";
      // Hidden file inputs stay actionable (the upload tool targets them).
      if (!visible(el) && !isFileInput) continue;
      out.push(el);
      budget.used++;
      frameOf.set(el, framePath);
      // Pierce open shadow roots of descendants.
      if (el.shadowRoot) collectActionable(el.shadowRoot, out, framePath, budget);
    }
    var frames = root.querySelectorAll("iframe");
    for (var i = 0; i < frames.length && budget.used < budget.max; i++) {
      var fdoc = null;
      try {
        fdoc = frames[i].contentDocument;
      } catch (e) {
        fdoc = null; // cross-origin — not reachable
      }
      if (fdoc && fdoc.documentElement) {
        frameOf.set(frames[i], framePath);
        var sub = framePath ? framePath + "/" + i : String(i);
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
      path.push(p.tagName + "#" + idx);
      p = p.parentElement;
    }
    path.reverse();
    return [
      frameOf.get(el) || "",
      el.tagName,
      roleOf(el),
      nameOf(el),
      textOf(el),
      el.tagName.toLowerCase() === "a" ? el.getAttribute("href") || "" : "",
      path.join("/"),
    ].join("\u0001");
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

  // Element box in page coordinates: viewport box + every scroll offset
  // (window AND nested overflow containers — a modal/chat-pane scroll used to
  // skew coordinates and make human-mode clicks land off-target). For elements
  // inside same-origin iframes, each frame's box and scroll offsets are added
  // so page coordinates are always relative to the TOP document.
  function pageRectOf(el) {
    var r = el.getBoundingClientRect();
    var left = r.left;
    var top = r.top;
    var w = el.ownerDocument.defaultView;
    left += w.scrollX || 0;
    top += w.scrollY || 0;
    var p = el.parentElement;
    while (p) {
      if (p.scrollLeft || p.scrollTop) {
        left += p.scrollLeft;
        top += p.scrollTop;
      }
      p = p.parentElement;
    }
    var fr = w.frameElement;
    while (fr) {
      var ir = fr.getBoundingClientRect();
      left += ir.left;
      top += ir.top;
      var w2 = fr.ownerDocument.defaultView;
      left += w2.scrollX || 0;
      top += w2.scrollY || 0;
      var p2 = fr.parentElement;
      while (p2) {
        if (p2.scrollLeft || p2.scrollTop) {
          left += p2.scrollLeft;
          top += p2.scrollTop;
        }
        p2 = p2.parentElement;
      }
      fr = w2.frameElement;
    }
    return { left: left, top: top, width: r.width, height: r.height };
  }

  // Element box in TOP-viewport coordinates (screenshot grounding). Unlike
  // pageRectOf no scroll offsets are involved — screenshots show exactly the
  // visible viewport, so frame boxes just stack on top of each other.
  function viewportRectOf(el) {
    var r = el.getBoundingClientRect();
    var left = r.left;
    var top = r.top;
    var fr = el.ownerDocument.defaultView.frameElement;
    while (fr) {
      var ir = fr.getBoundingClientRect();
      left += ir.left;
      top += ir.top;
      fr = fr.ownerDocument.defaultView.frameElement;
    }
    return { left: left, top: top, width: r.width, height: r.height };
  }

  // De-duplicate collected elements (nested interactive wrappers, repeated
  // entries) and cap the list at MAX_ELEMENTS, preferring viewport-visible
  // elements so the model sees the most relevant interactables first.
  function dedupeAndCap(els) {
    var seen = {};
    var out = [];
    for (var i = 0; i < els.length; i++) {
      var el = els[i];
      // Signature: tag+role+name+text+href+coarse position so nearly-identical
      // stacked elements collapse into one. Buckets use PAGE coordinates so
      // scrolling doesn't change dedupe results between rounds.
      var pr = pageRectOf(el);
      var sig = [
        el.tagName,
        roleOf(el),
        nameOf(el),
        textOf(el),
        el.tagName.toLowerCase() === "a" ? el.getAttribute("href") || "" : "",
        Math.round(pr.left / 4),
        Math.round(pr.top / 4),
      ].join("\u0001");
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
    for (var k in seen) out.push(seen[k].el);
    if (out.length <= MAX_ELEMENTS) return out;
    var vw = window.innerWidth;
    var vh = window.innerHeight;
    var inView = [];
    var outView = [];
    for (var i = 0; i < out.length; i++) {
      var rr = viewportRectOf(out[i]);
      if (rr.top < vh && rr.bottom > 0 && rr.left < vw && rr.right > 0) {
        inView.push(out[i]);
      } else {
        outView.push(out[i]);
      }
    }
    return inView.concat(outView).slice(0, MAX_ELEMENTS);
  }

  // Assign (mostly stable) numeric ids to all actionable elements; returns
  // count. Rebuilds the id → element map so actions can reach shadow-DOM
  // targets too. An element keeps its previous id when its signature matches
  // an entry from the last round within 32px of its old page position.
  function index() {
    // Clear stale attributes through the map (reaches shadow DOM, which a
    // document.querySelectorAll can't), so a leftover data-xb-id can never
    // misroute a byId() lookup.
    idMap.forEach(function (el) {
      try { el.removeAttribute(DATA_ATTR); } catch (e) {}
    });
    idMap.clear();
    var els = dedupeAndCap(
      collectActionable(document.documentElement, [], "", { used: 0, max: 240 })
    );
    var nextSeen = {};
    var used = {}; // signature -> ids consumed this round, in DOM order
    for (var i = 0; i < els.length; i++) {
      var el = els[i];
      var sig = sigOf(el);
      var pr = pageRectOf(el);
      var prev = lastSeen[sig] || [];
      var id = null;
      for (var j = 0; j < prev.length; j++) {
        var rec = prev[j];
        if (rec.used) continue;
        if (Math.abs(rec.px - pr.left) <= 32 && Math.abs(rec.py - pr.top) <= 32) {
          id = rec.id;
          rec.used = true;
          break;
        }
      }
      if (id === null) {
        idCounter++;
        id = String(idCounter);
      }
      el.setAttribute(DATA_ATTR, id);
      idMap.set(id, el);
      (nextSeen[sig] = nextSeen[sig] || []).push({ id: id, px: pr.left, py: pr.top, used: false });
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
      return { error: "getState: " + String((e && e.message) || e) };
    }
  }

  function getStateInner() {
    index();
    var items = [];
    idMap.forEach(function (el, id) {
      // Page coordinates (incl. nested scroll-container offsets) for
      // human-mode real-mouse targeting; vx/vy viewport coordinates map
      // 1:1 onto screenshots (which only show the viewport).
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
      var fr = frameOf.get(el);
      if (fr) item.frame = fr;
      // Interaction state so the model doesn't try to click/fill dead controls.
      if (el.hasAttribute("disabled") || el.getAttribute("aria-disabled") === "true")
        item.disabled = true;
      if (el.getAttribute("aria-expanded") !== null)
        item.ariaExpanded = el.getAttribute("aria-expanded");
      // Current form state so the model knows what's typed/checked already.
      if (tag === "input" || tag === "textarea" || tag === "select") {
        var v = el.value;
        if (typeof v === "string" && v.length > 60) v = v.slice(0, 57) + "...";
        item.value = v;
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
      items.push(item);
    });
    var out = {
      url: location.href,
      title: document.title || "",
      // The visible body text, capped to keep prompt size sane.
      text: (document.body && document.body.innerText ? document.body.innerText : "")
        .slice(0, 2000),
      // Scroll offsets + device pixel ratio: human-like (real mouse/keyboard)
      // mode converts these page coordinates to screen coordinates. Screenshot
      // pixels = CSS px × dpr (annotations are drawn at dpr scale).
      scrollX: Math.round(window.scrollX || 0),
      scrollY: Math.round(window.scrollY || 0),
      dpr: window.devicePixelRatio || 1,
      // Responsive context (desktop vs mobile layout detection).
      viewport: { w: window.innerWidth, h: window.innerHeight },
      elements: items,
    };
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
    // DOM delta since the previous getState() — lets the agent see whether its
    // click/fill actually changed the page (v8, automation mode only).
    out.changes = takeChanges();
    return out;
  }

  function byId(id) {
    id = String(id);
    // The map reaches shadow-root elements querySelector can't see. No
    // querySelector fallback here: a stale data-xb-id attribute could point at
    // an element that is no longer in the state list — better to fail loudly
    // and let the engine refresh the state than to click the wrong element.
    var el = idMap.get(id);
    if (el && el.isConnected) return el;
    return null;
  }

  // Lower-cased label + href of an indexed element — the engine's danger check
  // uses this so shadow-DOM targets are inspected too (byId, not querySelector).
  // Third element = whether the element still exists in the current index.
  function targetInfo(id) {
    var el = byId(id);
    if (!el) return ["", "", false];
    return [
      (el.innerText || el.getAttribute("aria-label") || el.getAttribute("title") || "")
        .toLowerCase(),
      (el.getAttribute("href") || "").toLowerCase(),
      true,
    ];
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
  var hlElements = new Set(); // currently highlighted elements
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
    hlElements.add(el);
    el.style.outline = "2px solid #00E676";
    el.style.outlineOffset = "2px";
    if (!hlBadge) {
      // One numbered badge for the primary target (the first highlight). Marked
      // so the change tracker (v8) can ignore the badge's own DOM churn.
      var doc = el.ownerDocument;
      var badge = doc.createElement("div");
      badge.setAttribute("data-xb-hl", "1");
      badge.textContent = String(id);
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
    return { ok: true, id: String(id) };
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
    hlElements.forEach(function (el) {
      if (el.isConnected) {
        el.style.outline = "";
        el.style.outlineOffset = "";
      }
    });
    hlElements.clear();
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

  function installChangeTracker() {
    if (changeObs) return;
    // Baseline URL/title at install time so the first getState() doesn't
    // report a spurious urlChanged/titleChanged.
    changeCounts = { added: 0, removed: 0, attr: 0, first: "", url: location.href, title: document.title };
    changeObs = new MutationObserver(function (mutations) {
      for (var i = 0; i < mutations.length; i++) {
        var m = mutations[i];
        // Skip the engine's own bookkeeping: data-xb-id rewrites from index()
        // and the highlight badge (data-xb-hl) must not look like page changes.
        if (isEngineNode(m.target)) continue;
        if (m.type === "attributes") {
          if (m.attributeName === DATA_ATTR) continue;
          changeCounts.attr++;
        } else if (m.type === "childList") {
          if (m.addedNodes && m.addedNodes.length) {
            for (var k = 0; k < m.addedNodes.length; k++) {
              if (isEngineNode(m.addedNodes[k])) continue;
              changeCounts.added++;
              if (!changeCounts.first) changeCounts.first = nodeBrief(m.addedNodes[k]);
            }
          }
          if (m.removedNodes && m.removedNodes.length) {
            for (var k2 = 0; k2 < m.removedNodes.length; k2++) {
              if (isEngineNode(m.removedNodes[k2])) continue;
              changeCounts.removed++;
            }
          }
        }
      }
    });
    changeObs.observe(document.documentElement, {
      childList: true,
      subtree: true,
      attributes: true,
      characterData: false,
    });
  }

  // True for nodes the engine itself creates or mutates (highlight badge, and
  // element-attribute rewrites during index()). These are excluded from the
  // change summary so the agent only sees real page changes.
  function isEngineNode(n) {
    return (
      n &&
      n.nodeType === 1 &&
      n.getAttribute &&
      n.getAttribute("data-xb-hl") !== null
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
    changeCounts = { added: 0, removed: 0, attr: 0, first: "", url: location.href, title: document.title };
    return out;
  }

  // The topmost element at the target's center — used to detect occlusion by
  // cookie banners / modal overlays that would swallow a real click.
  // elementFromPoint is per-document, so iframe targets are hit-tested inside
  // their own frame document (same-origin only, which is all we can reach).
  function topAtCenter(el) {
    var r = el.getBoundingClientRect();
    if (r.width === 0 || r.height === 0) return null;
    try {
      return el.ownerDocument.elementFromPoint(
        r.left + r.width / 2,
        r.top + r.height / 2
      );
    } catch (e) {
      return null;
    }
  }

  // Pre-click sanity: disabled controls and elements covered by an overlay.
  // Returns {ok:true} or {ok:false, error}.
  function checkInteractable(el, id) {
    if (el.hasAttribute("disabled") || el.getAttribute("aria-disabled") === "true") {
      return { ok: false, error: "element " + id + " is disabled" };
    }
    var top = topAtCenter(el);
    if (top && top !== el && !el.contains(top)) {
      var t = (top.innerText || top.getAttribute("aria-label") || top.tagName || "").trim();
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

  function click(id) {
    var el = byId(id);
    if (!el) {
      return {
        ok: false,
        error: "element " + id + " not found (page updated; call getState() for fresh ids)",
      };
    }
    // Instant scroll: a smooth scroll would keep shifting the page while the
    // click fires, leaving the target half-scrolled and coordinates stale.
    scrollIntoViewDeep(el);
    var check = checkInteractable(el, id);
    if (!check.ok) return check;
    // Record the pre-click URL so the probe can detect navigation.
    lastClickUrl = location.href;
    el.click();
    return { ok: true };
  }

  // Effect probe: the engine calls this ~300ms after a successful click to
  // report what observably changed (navigation, element removed, focus moved)
  // so the model can tell the click actually took effect instead of blindly
  // re-clicking. Kept synchronous on purpose — eval_with_callback doesn't await
  // promises, so the probe is a separate eval the engine schedules.
  function clickProbe(id) {
    var el = idMap.get(String(id));
    // Focus lives in the element's own frame document (activeElement is
    // frame-local), so compare there for iframe targets.
    var active = el
      ? el.ownerDocument.activeElement
      : document.activeElement;
    return {
      urlChanged: location.href !== lastClickUrl,
      targetGone: !el || !el.isConnected,
      focused:
        !!el &&
        !!active &&
        (active === el || el.contains(active)),
    };
  }

  function fill(id, value) {
    var el = byId(id);
    if (!el) {
      return {
        ok: false,
        error: "element " + id + " not found (page updated; call getState() for fresh ids)",
      };
    }
    if (el.hasAttribute("disabled") || el.getAttribute("aria-disabled") === "true") {
      return { ok: false, error: "element " + id + " is disabled" };
    }
    if (el.readOnly) {
      return { ok: false, error: "element " + id + " is read-only" };
    }
    el.focus();
    // contenteditable regions hold text in textContent, not .value.
    if (el.isContentEditable) {
      el.textContent = value;
      el.dispatchEvent(new Event("input", { bubbles: true }));
      el.dispatchEvent(new Event("change", { bubbles: true }));
      return { ok: true };
    }
    var tag = el.tagName.toLowerCase();
    if (tag === "input" || tag === "textarea" || tag === "select") {
      // Use the NATIVE prototype setter so React controlled inputs treat this
      // as a real user change — a direct `el.value = ...` is rolled back by
      // React's value tracker on the next render.
      var proto =
        tag === "input" ? window.HTMLInputElement.prototype :
        tag === "textarea" ? window.HTMLTextAreaElement.prototype :
        window.HTMLSelectElement.prototype;
      var desc = proto && Object.getOwnPropertyDescriptor(proto, "value");
      if (desc && desc.set) {
        desc.set.call(el, value);
      } else {
        el.value = value;
      }
      el.dispatchEvent(new Event("input", { bubbles: true }));
      el.dispatchEvent(new Event("change", { bubbles: true }));
      return { ok: true };
    }
    return { ok: false, error: "element " + id + " is not a text input" };
  }

  function scroll(direction) {
    var amt = window.innerHeight * 0.8;
    if (direction === "up") window.scrollBy(0, -amt);
    else window.scrollBy(0, amt);
    return { ok: true };
  }

  // Scroll an inner scroll container (modal, chat pane, overflow:auto box).
  function scrollElement(id, dy, dx) {
    var el = byId(id);
    if (!el) return { ok: false, error: "element " + id + " not found" };
    el.scrollBy({ top: dy || 0, left: dx || 0, behavior: "auto" });
    return { ok: true, top: el.scrollTop, left: el.scrollLeft };
  }

  // Extract the article text as plain text (no markdown dependency injected).
  // Falls back to a heuristic main-content grab.
  function extract() {
    var main =
      document.querySelector("article") ||
      document.querySelector("main") ||
      document.querySelector('[role="main"]');
    var root = main || document.body;
    var text = root ? root.innerText.trim() : "";
    return {
      url: location.href,
      title: document.title || "",
      text: text,
    };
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

  // Highlight all occurrences of `query` (case-insensitive) and jump to the
  // next one. Returns {count, index} (1-based). Empty query clears marks.
  function findInPage(query, forward) {
    if (findMarks.length) clearFind();
    var q = (query || "").toLowerCase();
    if (!q) return { count: 0, index: 0 };

    var walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT, {
      acceptNode: function (node) {
        var p = node.parentElement;
        if (!p) return NodeFilter.FILTER_REJECT;
        var tag = p.tagName.toLowerCase();
        if (tag === "script" || tag === "style" || tag === "xb-find-mark")
          return NodeFilter.FILTER_REJECT;
        return node.nodeValue && node.nodeValue.toLowerCase().indexOf(q) !== -1
          ? NodeFilter.FILTER_ACCEPT
          : NodeFilter.FILTER_REJECT;
      },
    });

    var nodes = [];
    var n;
    while ((n = walker.nextNode())) nodes.push(n);

    for (var i = 0; i < nodes.length; i++) {
      var node = nodes[i];
      var text = node.nodeValue;
      var lower = text.toLowerCase();
      var idx = 0;
      var frag = document.createDocumentFragment();
      var pos;
      while ((pos = lower.indexOf(q, idx)) !== -1) {
        if (pos > idx) frag.appendChild(document.createTextNode(text.slice(idx, pos)));
        var mark = document.createElement("xb-find-mark");
        mark.className = FIND_MARK;
        mark.style.cssText =
          "background:#ffe66b;color:#000;border-radius:2px;padding:0 1px;";
        mark.textContent = text.slice(pos, pos + q.length);
        frag.appendChild(mark);
        findMarks.push(mark);
        idx = pos + q.length;
      }
      if (idx < text.length) frag.appendChild(document.createTextNode(text.slice(idx)));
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
    if (cur) cur.scrollIntoView({ block: "center", behavior: "smooth" });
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

  // Resolve a single field from a container element.
  // field = { selector, attr?, text? } where attr is "href"/"src"/... and text
  // defaults to innerText. Returns "" if not found.
  function readField(container, field) {
    var el = field.selector ? container.querySelector(field.selector) : container;
    if (!el) return "";
    if (field.attr) return el.getAttribute(field.attr) || "";
    return (el.innerText || el.textContent || "").trim();
  }

  // Extract a list of records from a list page.
  // opts = { selector, fields: { name: {selector, attr?} } }
  // Each element matching `selector` becomes one record; `fields` maps output
  // keys to {selector, attr?} resolved relative to that element.
  function extractAll(opts) {
    opts = opts || {};
    var sel = opts.selector || opts.container;
    var fields = opts.fields || {};
    var containers = sel ? Array.from(document.querySelectorAll(sel)) : [];
    var rows = containers.map(function (c) {
      var row = {};
      for (var key in fields) {
        if (Object.prototype.hasOwnProperty.call(fields, key)) {
          row[key] = readField(c, fields[key] || {});
        }
      }
      return row;
    });
    return { count: rows.length, rows: rows, url: location.href };
  }

  // Extract a single record (one container) by selector + fields.
  function extractStructured(opts) {
    opts = opts || {};
    var root = opts.selector ? document.querySelector(opts.selector) : document.body;
    if (!root) return { found: false, row: {}, url: location.href };
    var fields = opts.fields || {};
    var row = {};
    for (var key in fields) {
      if (Object.prototype.hasOwnProperty.call(fields, key)) {
        row[key] = readField(root, fields[key] || {});
      }
    }
    return { found: true, row: row, url: location.href };
  }

  // Extract a <table> to { headers: [...], rows: [[...]] }. Handles colspan by
  // repeating the last header value into merged cells.
  function extractTable(opts) {
    opts = opts || {};
    var table = document.querySelector(opts.selector || "table");
    if (!table) return { found: false, headers: [], rows: [], url: location.href };
    var headers = [];
    var thead = table.querySelector("thead");
    var firstRow = (thead && thead.querySelector("tr")) || table.querySelector("tr");
    if (firstRow) {
      headers = Array.from(firstRow.querySelectorAll("th,td")).map(function (c) {
        return (c.innerText || c.textContent || "").trim();
      });
    }
    var body = table.querySelector("tbody") || table;
    var rows = Array.from(body.querySelectorAll("tr"))
      .filter(function (tr) {
        // Skip the header row in tbody.
        return tr !== firstRow;
      })
      .map(function (tr) {
        return Array.from(tr.querySelectorAll("td,th")).map(function (c) {
          return (c.innerText || c.textContent || "").trim();
        });
      });
    return { found: true, headers: headers, rows: rows, url: location.href };
  }

  // Extract all links on the page (optionally scoped by selector).
  function extractLinks(opts) {
    opts = opts || {};
    var scope = opts.selector ? document.querySelector(opts.selector) : document;
    var root = scope || document;
    var anchors = Array.from(root.querySelectorAll("a[href]"));
    var links = anchors.map(function (a) {
      return {
        text: (a.innerText || a.textContent || "").trim().slice(0, 120),
        href: a.href,
      };
    });
    return { count: links.length, links: links, url: location.href };
  }

  // --- waiting primitives (SPA / pagination) --------------------------------

  // Wait for a selector to reach a given state (Playwright-style):
  //   attached  — present in the DOM (any visibility)
  //   visible   — attached and visible (default)
  //   hidden    — attached but hidden
  //   detached  — absent from the DOM
  function waitForSelector(selector, timeout, state) {
    timeout = timeout || 8000;
    state = state || "visible";
    return new Promise(function (resolve) {
      function satisfied() {
        var el = null;
        try { el = document.querySelector(selector); } catch (e) {}
        if (state === "attached") return !!el;
        if (state === "detached") return !el;
        if (state === "hidden") return !!el && !visible(el);
        return !!el && visible(el);
      }
      if (satisfied()) return resolve({ found: true, state: state });
      var start = Date.now();
      var obs = new MutationObserver(function () {
        if (satisfied()) {
          obs.disconnect();
          resolve({ found: true, state: state });
        } else if (Date.now() - start > timeout) {
          obs.disconnect();
          resolve({ found: false, state: state });
        }
      });
      obs.observe(document.documentElement, {
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ["class", "style", "hidden"],
      });
      // Hard timeout fallback in case MutationObserver stalls.
      setTimeout(function () {
        obs.disconnect();
        resolve({ found: satisfied(), state: state });
      }, timeout);
    });
  }

  // Wait for the document to reach a given readyState (default "complete").
  function waitForLoad(timeout) {
    timeout = timeout || 15000;
    return new Promise(function (resolve) {
      var state = document.readyState;
      if (state === "complete" || state === "interactive") {
        // Small settle delay for late JS rendering.
        setTimeout(function () { resolve({ ready: true }); }, 300);
        return;
      }
      window.addEventListener("load", function () {
        setTimeout(function () { resolve({ ready: true }); }, 300);
      }, { once: true });
      setTimeout(function () { resolve({ ready: false }); }, timeout);
    });
  }

  // Wait until location.href contains `substring` (polling — handles SPA
  // navigations that never fire a full load event).
  function waitForUrl(substring, timeout) {
    timeout = timeout || 10000;
    var start = Date.now();
    return new Promise(function (resolve) {
      (function poll() {
        if (!substring || location.href.indexOf(substring) !== -1) {
          resolve({ matched: true, url: location.href });
        } else if (Date.now() - start > timeout) {
          resolve({ matched: false, url: location.href });
        } else {
          setTimeout(poll, 200);
        }
      })();
    });
  }

  // --- extra interactions ----------------------------------------------------

  // Read attributes of an indexed element.
  function getAttrs(id, attrs) {
    var el = byId(id);
    if (!el) return { ok: false, error: "element " + id + " not found" };
    var out = {};
    (attrs || []).forEach(function (a) { out[a] = el.getAttribute(a); });
    return { ok: true, attrs: out };
  }

  // Select an <option> in a <select> — by value first, else by visible label
  // text (labels often differ from values, e.g. "United States" vs "us").
  function selectOption(id, value, label) {
    var el = byId(id);
    if (!el) return { ok: false, error: "element " + id + " not found" };
    if (el.tagName.toLowerCase() !== "select") {
      return { ok: false, error: "element " + id + " is not a <select>" };
    }
    var opts = el.options;
    var target = null;
    if (value) {
      for (var i = 0; i < opts.length; i++) {
        if (String(opts[i].value) === String(value)) { target = opts[i]; break; }
      }
    }
    if (!target && label) {
      var lw = label.toLowerCase();
      for (var i = 0; i < opts.length; i++) {
        if (opts[i].text.trim().toLowerCase() === lw) { target = opts[i]; break; }
      }
    }
    if (!target) {
      return {
        ok: false,
        error: "no option matching value '" + (value || "") + "'" +
          (label ? " or label '" + label + "'" : ""),
      };
    }
    el.value = target.value;
    el.dispatchEvent(new Event("change", { bubbles: true }));
    return { ok: true, selected: target.value, text: target.text.trim().slice(0, 80) };
  }

  var KEYCODES = {
    enter: 13, return: 13, escape: 27, esc: 27, tab: 9, backspace: 8,
    delete: 46, del: 46, insert: 45, home: 36, end: 35, pageup: 33,
    pagedown: 34, arrowup: 38, up: 38, arrowdown: 40, down: 40, arrowleft: 37,
    left: 37, arrowright: 39, right: 39, space: 32, " ": 32, shift: 16,
    control: 17, ctrl: 17, alt: 18, capslock: 20, meta: 91, win: 91,
  };

  // Dispatch keydown/keypress/keyup for a named key, supporting modifier
  // combos ("ctrl+enter", "alt+shift+1"). Populates the legacy keyCode/which
  // fields for sites that still branch on them.
  function pressKey(key) {
    var parts = String(key || "")
      .split(/\+|-/)
      .map(function (s) { return s.trim().toLowerCase(); })
      .filter(Boolean);
    if (!parts.length) return { ok: false, error: "empty key" };
    var ctrl = false, shift = false, alt = false, meta = false, main = null;
    for (var i = 0; i < parts.length; i++) {
      var p = parts[i];
      if (p === "ctrl" || p === "control") ctrl = true;
      else if (p === "shift") shift = true;
      else if (p === "alt") alt = true;
      else if (p === "meta" || p === "win" || p === "cmd") meta = true;
      else if (main === null) main = p;
      else return { ok: false, error: "unexpected key: " + p };
    }
    if (!main) return { ok: false, error: "missing key (only modifiers given)" };
    var keyCode = KEYCODES[main];
    if (!keyCode && main.length === 1) keyCode = main.toUpperCase().charCodeAt(0);
    var opts = {
      bubbles: true,
      cancelable: true,
      key: main,
      code: main,
      ctrlKey: ctrl,
      shiftKey: shift,
      altKey: alt,
      metaKey: meta,
    };
    var el = document.activeElement || document.body;
    ["keydown", "keypress", "keyup"].forEach(function (type) {
      var ev = new KeyboardEvent(type, opts);
      // keyCode/which aren't in the KeyboardEventInit dict — attach explicitly.
      try {
        Object.defineProperty(ev, "keyCode", { value: keyCode });
        Object.defineProperty(ev, "which", { value: keyCode });
      } catch (e) {}
      el.dispatchEvent(ev);
    });
    return { ok: true };
  }

  // Hover an indexed element (for menus that reveal on hover). Pointer events
  // first (modern handlers), then mouse events (legacy ones). CSS :hover
  // itself needs a REAL pointer — use 仿人 (human) mode for that.
  function hover(id) {
    var el = byId(id);
    if (!el) return { ok: false, error: "element " + id + " not found" };
    var r = el.getBoundingClientRect();
    var cx = r.left + r.width / 2;
    var cy = r.top + r.height / 2;
    var common = { bubbles: true, cancelable: true, clientX: cx, clientY: cy };
    try { el.dispatchEvent(new PointerEvent("pointerover", common)); } catch (e) {}
    try { el.dispatchEvent(new PointerEvent("pointerenter", common)); } catch (e) {}
    try { el.dispatchEvent(new PointerEvent("pointermove", common)); } catch (e) {}
    el.dispatchEvent(new MouseEvent("mouseover", common));
    el.dispatchEvent(new MouseEvent("mouseenter", common));
    el.dispatchEvent(new MouseEvent("mousemove", common));
    return { ok: true };
  }

  // Upload a file into an <input type=file>. The bytes arrive as base64 (read
  // by Rust from disk); we rebuild a real File so the site sees a genuine
  // selection via DataTransfer + change event.
  function uploadFile(id, name, base64, mime) {
    var el = byId(id);
    if (!el) return { ok: false, error: "element " + id + " not found" };
    if (el.tagName.toLowerCase() !== "input" || el.type !== "file") {
      return { ok: false, error: "element " + id + " is not a file input" };
    }
    var bytes;
    try {
      var bin = atob(base64);
      bytes = new Uint8Array(bin.length);
      for (var i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    } catch (e) {
      return { ok: false, error: "bad base64 payload" };
    }
    var file = new File([bytes], name || "upload.bin", { type: mime || "" });
    var dt = new DataTransfer();
    dt.items.add(file);
    el.files = dt.files;
    el.dispatchEvent(new Event("input", { bubbles: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
    return { ok: true, name: file.name, size: file.size };
  }

  // Drag an indexed element onto another: HTML5 DnD events plus a pointer-event
  // fallback (sliders, canvas drag, custom handlers).
  function drag(fromId, toId) {
    var from = byId(fromId);
    var to = byId(toId);
    if (!from) return { ok: false, error: "source element " + fromId + " not found" };
    if (!to) return { ok: false, error: "target element " + toId + " not found" };
    var r1 = from.getBoundingClientRect();
    var r2 = to.getBoundingClientRect();
    var x1 = r1.left + r1.width / 2;
    var y1 = r1.top + r1.height / 2;
    var x2 = r2.left + r2.width / 2;
    var y2 = r2.top + r2.height / 2;

    // HTML5 drag & drop path.
    try {
      var dt = new DataTransfer();
      var dOpts = function (x, y) {
        return {
          bubbles: true, cancelable: true, dataTransfer: dt,
          clientX: x, clientY: y,
        };
      };
      from.dispatchEvent(new DragEvent("dragstart", dOpts(x1, y1)));
      to.dispatchEvent(new DragEvent("dragenter", dOpts(x2, y2)));
      to.dispatchEvent(new DragEvent("dragover", dOpts(x2, y2)));
      to.dispatchEvent(new DragEvent("drop", dOpts(x2, y2)));
      from.dispatchEvent(new DragEvent("dragend", dOpts(x2, y2)));
    } catch (e) { /* fall through to the pointer path */ }

    // Pointer-event path.
    try {
      var pOpts = function (x, y) {
        return {
          bubbles: true, cancelable: true, clientX: x, clientY: y,
          pointerId: 1, isPrimary: true, button: 0, buttons: 1,
          pointerType: "mouse",
        };
      };
      from.dispatchEvent(new PointerEvent("pointerdown", pOpts(x1, y1)));
      from.dispatchEvent(new MouseEvent("mousedown", pOpts(x1, y1)));
      for (var i = 1; i <= 5; i++) {
        var x = x1 + ((x2 - x1) * i) / 5;
        var y = y1 + ((y2 - y1) * i) / 5;
        var over = document.elementFromPoint(x, y) || to;
        over.dispatchEvent(new PointerEvent("pointermove", pOpts(x, y)));
        document.dispatchEvent(new MouseEvent("mousemove", pOpts(x, y)));
      }
      to.dispatchEvent(new PointerEvent("pointerup", pOpts(x2, y2)));
      to.dispatchEvent(new MouseEvent("mouseup", pOpts(x2, y2)));
    } catch (e) { /* best-effort */ }
    return { ok: true };
  }

  // --- linkage mode (Page ↔ AI) ----------------------------------------------

  var linkageEnabled = false;
  var linkageBubble = null; // shadow host element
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
    return host;
  }

  function showBubble(x, y) {
    var host = createBubble();
    var btn = host.shadowRoot.querySelector(".xbr-bubble");
    host.style.left = x + "px";
    host.style.top = y + "px";
    btn.classList.add("show");
    // Auto-hide after 4s
    clearTimeout(linkageTimer);
    linkageTimer = setTimeout(hideBubble, 4000);
  }

  function hideBubble() {
    clearTimeout(linkageTimer);
    if (linkageBubble) {
      var btn = linkageBubble.shadowRoot.querySelector(".xbr-bubble");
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
      var sx = window.scrollX || 0;
      var sy = window.scrollY || 0;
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
    linkageEnabled = false;
    hideBubble();
    document.removeEventListener("mouseup", onSelectionMouseUp, true);
    document.removeEventListener("mousedown", onLinkageDocClick, true);
    if (linkageBubble && linkageBubble.parentNode) {
      linkageBubble.parentNode.removeChild(linkageBubble);
      linkageBubble = null;
    }
  }

  // --- automation mode & observability ----------------------------------------
  //
  // While an agent run (or an external MCP client) is driving the browser, Rust
  // flips the page into "automation mode" via setAutomation(true). Only then do
  // we install console / network / dialog capture wrappers — ordinary human
  // browsing is never slowed or altered. Buffers are page-local (the script
  // re-runs on every top-level navigation) and live-bounded; Rust re-applies
  // automation after each navigation.

  var automationDepth = 0;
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
  var fetchOrig = null;
  var xhrOpenOrig = null;
  var xhrSendOrig = null;
  var perfObs = null;
  var dialogsInstalled = false;
  var dialogOrig = null;

  function fmtArg(a) {
    if (a === null) return "null";
    if (a === undefined) return "undefined";
    if (typeof a === "string") return a;
    if (a instanceof Error) return a.message || String(a);
    try { return JSON.stringify(a); } catch (e) { return String(a); }
  }

  function pushBuffer(buf, cap, entry) {
    buf.push(entry);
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
    // fetch: exact status + failure info.
    fetchOrig = window.fetch;
    window.fetch = function (input, init) {
      var start = performance.now();
      var url = typeof input === "string" ? input : (input && input.url) || String(input);
      var method = ((init && init.method) || (input && input.method) || "GET").toUpperCase();
      return fetchOrig.apply(this, arguments).then(
        function (resp) {
          pushBuffer(networkBuffer, NET_CAP, {
            type: "fetch", method: method, url: url,
            status: resp.status, ok: resp.ok,
            duration: Math.round(performance.now() - start), time: Date.now(),
          });
          return resp;
        },
        function (err) {
          pushBuffer(networkBuffer, NET_CAP, {
            type: "fetch", method: method, url: url,
            status: 0, ok: false, failed: true,
            error: String((err && err.message) || err),
            duration: Math.round(performance.now() - start), time: Date.now(),
          });
          throw err;
        }
      );
    };
    // XHR: same status capture via loadend.
    xhrOpenOrig = XMLHttpRequest.prototype.open;
    xhrSendOrig = XMLHttpRequest.prototype.send;
    XMLHttpRequest.prototype.open = function (method, url) {
      this._xbr = { method: String(method || "GET").toUpperCase(), url: String(url), start: performance.now() };
      return xhrOpenOrig.apply(this, arguments);
    };
    XMLHttpRequest.prototype.send = function () {
      var self = this;
      this.addEventListener("loadend", function () {
        var m = self._xbr || {};
        pushBuffer(networkBuffer, NET_CAP, {
          type: "xhr", method: m.method || "GET", url: m.url || "",
          status: self.status, ok: self.status >= 200 && self.status < 300,
          failed: self.status === 0,
          duration: Math.round(performance.now() - (m.start || performance.now())),
          time: Date.now(),
        });
      });
      return xhrSendOrig.apply(this, arguments);
    };
    // Resource Timing covers everything else (img/css/script...). No HTTP
    // status for those — duration/size are the signal.
    if (typeof PerformanceObserver !== "undefined") {
      try {
        perfObs = new PerformanceObserver(function (list) {
          var entries = list.getEntries();
          for (var i = 0; i < entries.length; i++) {
            var e = entries[i];
            if (e.initiatorType === "fetch" || e.initiatorType === "xmlhttprequest") continue;
            pushBuffer(networkBuffer, NET_CAP, {
              type: e.initiatorType || "resource", method: "GET", url: e.name,
              status: 0, ok: true,
              duration: Math.round(e.duration), transferSize: e.transferSize || 0,
              time: Date.now(),
            });
          }
        });
        perfObs.observe({ entryTypes: ["resource"] });
      } catch (e) {
        perfObs = null;
      }
    }
  }

  function restoreNetworkCapture() {
    if (!networkInstalled) return;
    networkInstalled = false;
    if (fetchOrig) window.fetch = fetchOrig;
    if (xhrOpenOrig) XMLHttpRequest.prototype.open = xhrOpenOrig;
    if (xhrSendOrig) XMLHttpRequest.prototype.send = xhrSendOrig;
    fetchOrig = null;
    xhrOpenOrig = null;
    xhrSendOrig = null;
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
      pushBuffer(dialogBuffer, DIALOG_CAP, { type: "alert", message: String(msg), time: Date.now() });
    };
    window.confirm = function (msg) {
      pushBuffer(dialogBuffer, DIALOG_CAP, {
        type: "confirm", message: String(msg), time: Date.now(),
        response: dialogResponses.confirm,
      });
      return dialogResponses.confirm;
    };
    window.prompt = function (msg, def) {
      pushBuffer(dialogBuffer, DIALOG_CAP, {
        type: "prompt", message: String(msg), time: Date.now(),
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
    if (on) {
      automationDepth++;
      if (automationDepth === 1) {
        installConsoleCapture();
        installNetworkCapture();
        installDialogCapture();
        installChangeTracker();
      }
    } else {
      if (automationDepth > 0) automationDepth--;
      if (automationDepth === 0) {
        restoreConsoleCapture();
        restoreNetworkCapture();
        restoreDialogCapture();
        uninstallChangeTracker();
        clearHighlights();
      }
    }
    return { automation: automationDepth > 0, buffered: consoleBuffer.length + networkBuffer.length + dialogBuffer.length };
  }

  // Most recent `limit` console messages, optionally filtered by level.
  function getConsoleMessages(opts) {
    opts = opts || {};
    var level = opts.level ? String(opts.level).toLowerCase() : "";
    var limit = Math.max(1, opts.limit || 50);
    var out = [];
    for (var i = consoleBuffer.length - 1; i >= 0 && out.length < limit; i--) {
      var m = consoleBuffer[i];
      if (level && m.level !== level) continue;
      out.unshift(m);
    }
    return { count: out.length, messages: out };
  }

  // Most recent `limit` network requests, optionally filtered by URL substring
  // or status code (0 = failed/unfinished).
  function getNetworkRequests(opts) {
    opts = opts || {};
    var url = opts.url ? String(opts.url).toLowerCase() : "";
    var status = opts.status ? Number(opts.status) : 0;
    var limit = Math.max(1, opts.limit || 50);
    var out = [];
    for (var i = networkBuffer.length - 1; i >= 0 && out.length < limit; i--) {
      var n = networkBuffer[i];
      if (url && n.url.toLowerCase().indexOf(url) === -1) continue;
      if (status && n.status !== status) continue;
      out.unshift(n);
    }
    return { count: out.length, requests: out };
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
    return ARIA_TAG_ROLES[tag] || "";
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

    function walk(el, depth, out) {
      if (count >= maxNodes) {
        budgetExceeded = true;
        return;
      }
      if (depth > 8) return;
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
        var id = el.getAttribute(DATA_ATTR);
        if (id) node.xbId = id;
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
          var kids = el.children || [];
          for (var i = 0; i < kids.length && count < maxNodes; i++) {
            walk(kids[i], depth + 1, children);
          }
        }
        if (children.length) node.children = children;
        out.push(node);
      } else {
        var all = el.children || [];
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
    return { count: count, truncated: budgetExceeded, url: location.href, tree: tree };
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
      issues.push({ rule: rule, severity: severity, target: target, detail: detail });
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
        var ids = {};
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
    if (!el) {
      return {
        ok: false,
        error: "element " + id + " not found (page updated; call getState() for fresh ids)",
      };
    }
    scrollIntoViewDeep(el);
    var check = checkInteractable(el, id);
    if (!check.ok) return check;
    var r = el.getBoundingClientRect();
    var cx = r.left + r.width / 2;
    var cy = r.top + r.height / 2;
    var doc = el.ownerDocument;
    lastClickUrl = location.href;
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
        try { el.dispatchEvent(new PointerEvent(type, opts)); } catch (e) {}
      } else {
        try { el.dispatchEvent(new MouseEvent(type, opts)); } catch (e) {}
      }
    }
    fire("pointerdown", 1, 1); fire("mousedown", 1, 1);
    fire("pointerup", 1, 0); fire("mouseup", 1, 0); fire("click", 1, 0);
    fire("pointerdown", 2, 1); fire("mousedown", 2, 1);
    fire("pointerup", 2, 0); fire("mouseup", 2, 0); fire("click", 2, 0);
    try {
      el.dispatchEvent(new MouseEvent("dblclick", {
        bubbles: true, cancelable: true, clientX: cx, clientY: cy,
        button: 0, detail: 2, view: doc.defaultView,
      }));
    } catch (e) {}
    return { ok: true };
  }

  // Move keyboard focus to an indexed element (reveal focus styles, prepare
  // for typing) without clicking it.
  function focusElement(id) {
    var el = byId(id);
    if (!el) return { ok: false, error: "element " + id + " not found" };
    scrollIntoViewDeep(el);
    if (el.hasAttribute("disabled") || el.getAttribute("aria-disabled") === "true") {
      return { ok: false, error: "element " + id + " is disabled" };
    }
    try { el.focus({ preventScroll: true }); } catch (e) {
      try { el.focus(); } catch (e2) {}
    }
    var active = el.ownerDocument.activeElement;
    return {
      ok: true,
      focused: active === el || el.contains(active),
    };
  }

  // --- install --------------------------------------------------------------

  window.__xbr = {
    __installed: true,
    version: 8,
    reportMeta: reportMeta,
    index: index,
    getState: getState,
    click: click,
    clickProbe: clickProbe,
    fill: fill,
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
    // extra interactions
    getAttrs: getAttrs,
    selectOption: selectOption,
    pressKey: pressKey,
    hover: hover,
    targetInfo: targetInfo,
    uploadFile: uploadFile,
    drag: drag,
    // automation mode + observability (v7)
    setAutomation: setAutomation,
    getConsoleMessages: getConsoleMessages,
    getNetworkRequests: getNetworkRequests,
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

  // Passive reporting hooks.
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", reportMeta, { once: true });
  } else {
    reportMeta();
  }
  window.addEventListener("load", reportMeta, { once: true });
  var lastTitle = document.title;
  setInterval(function () {
    if (document.title !== lastTitle) {
      lastTitle = document.title;
      reportMeta();
    }
  }, 1500);
})();
