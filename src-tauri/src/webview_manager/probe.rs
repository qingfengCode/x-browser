//! Shared eval helpers and real-input probe sequences (click/hover).

use super::*;
use std::sync::LazyLock;

// --- shared eval helper -----------------------------------------------------

/// Shared JS wrapper / promise-poll templates. `wrapper_templates.json` is the
/// single source of truth shared with the Vitest poison suite (M40) so tests
/// execute the exact strings Rust sends to `ExecuteScript`, never a hand-copied
/// mirror.
static WRAPPER_TEMPLATES: LazyLock<serde_json::Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../injection/wrapper_templates.json"))
        .expect("valid wrapper_templates.json")
});

/// Substitute placeholders in template `key` in ONE pass over the template
/// (`{marker_lit}` / `{slot_lit}` occurrences in the template are all replaced).
///
/// Single-pass scanning — never a chain of `str::replace` — guarantees that
/// substituted VALUES are never re-scanned: a script, promise expression,
/// marker or slot name containing literal text like `{script}`, `{slot_lit}` or
/// `{marker_lit}` is inserted verbatim and never corrupted as a placeholder.
fn render_wrapper_template(key: &str, replacements: &[(&str, &str)]) -> String {
    let tpl = WRAPPER_TEMPLATES
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while !rest.is_empty() {
        // Earliest placeholder occurrence in the remaining template slice.
        let mut earliest: Option<(usize, usize)> = None; // (byte_pos, rep_index)
        for (idx, (placeholder, _)) in replacements.iter().enumerate() {
            if placeholder.is_empty() {
                continue;
            }
            if let Some(pos) = rest
                .find(placeholder)
                .filter(|pos| earliest.is_none_or(|(best, _)| *pos < best))
            {
                earliest = Some((pos, idx));
            }
        }
        match earliest {
            Some((pos, idx)) => {
                out.push_str(&rest[..pos]);
                out.push_str(replacements[idx].1);
                rest = &rest[pos + replacements[idx].0.len()..];
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

/// Wrap a script as ONE EXPRESSION so the engine gets its value back — what a
/// raw `ExecuteScript` returns — inside a 2-element array-literal envelope:
/// `[0, value]` on completion, `[2, message]` when it throws. Callers never see
/// the envelope; [`decode_script_result`] unwraps it.
///
/// The envelope exists because WebView2's `ExecuteScript` reports "the script
/// THREW" and "the script completed with `undefined` / `null`" identically —
/// the JSON text `null` with a success HRESULT (wry: "Exception is ignored
/// because of the limitation on windows") — so a bare bridge call on a
/// document where `window.__xbr` is missing came back as `Ok(null)` and flowed
/// on as a successful no-result.
///
/// Everything around `script` avoids page-replaceable globals/prototypes:
/// - `window.__xbr.markEval` records the marker in the bridge's private closure
///   ring BEFORE `script` runs (so an unserializable result is never rerun);
/// - `[0, …]` / `[2, …]` are JS array literals (they never call the global
///   `Array` constructor or `Array.prototype` methods);
/// - errors are stringified by the frozen bridge's `errText` snapshot helper;
/// - NO `eval` / `Function` is called, so host-injected execution stays exempt
///   from the page's CSP (`script-src` without `'unsafe-eval'`).
///
/// The wrapper must not itself depend on the bridge being there: documents
/// that never get it (an error page, the PDF viewer, a privileged scheme) are
/// exactly where `get_state` polls with its "bridge not ready" probe. On such
/// a document the marker falls back to a plain `window` property compared by
/// strict equality — no builtin involved — and a thrown error is reported from
/// its own `message`; a bridge call then fails INSIDE the try as
/// `[2, "…"]`, not as the wrapper's bare `null` ("syntax error / navigating").
pub(crate) fn wrap_script(script: &str, marker: &str) -> String {
    let marker_lit = js_string(marker);
    render_wrapper_template(
        "wrap_script",
        &[("{marker_lit}", &marker_lit), ("{script}", script)],
    )
}

/// The second attempt of [`eval_webview`] / [`eval_user_code`] for code that is
/// not a single expression: run it as a function BODY and return the function's
/// result. Explicit `return` values come back verbatim; a body with no `return`
/// yields `undefined` (serialized inside the envelope as `[0, null]`). Top-level
/// `var` declarations are function-local — persist cross-call state on `window`
/// (`window.x = …`).
///
/// Guarded by the marker BEFORE running: if the marker from the expression
/// attempt is present, the first attempt already executed and only its value
/// failed native serialization, so the code must NOT run again. The bridge's
/// closure-private ring answers when the bridge is there, the `window`
/// fallback property otherwise (see [`wrap_script`]).
pub(crate) fn wrap_script_statements(script: &str, marker: &str) -> String {
    let marker_lit = js_string(marker);
    render_wrapper_template(
        "wrap_script_statements",
        &[("{marker_lit}", &marker_lit), ("{script}", script)],
    )
}

/// A Rust string as a JS string literal (JSON encoding — it cannot break out
/// into the surrounding script).
fn js_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// Unwrap the [`wrap_script`] envelope of a raw `ExecuteScript` result.
///
/// A script that ran ALWAYS arrives as the envelope array (the wrapper
/// returns nothing else), so:
/// - `[0, v]` → `Ok(v)` — including `Value::Null` for a completion value of
///   `undefined`/`null` (a wait slot still pending, a statement-only script);
/// - `[2, msg]` → `Err` — the script threw;
/// - `[4, msg]` → `Err` — the script ran, but its value cannot become JSON;
/// - anything else (typically a bare `null`: WebView2's answer when the
///   wrapper itself could not run — the embedded script has a SYNTAX error,
///   or no script context exists mid-navigation) → `Err`.
pub(crate) fn decode_script_result(raw: &str) -> Result<serde_json::Value, String> {
    let v: serde_json::Value = serde_json::from_str(raw).map_err(|e| {
        format!(
            "eval 结果不是有效 JSON（{}）: {}",
            e,
            crate::truncate_utf8(raw, 200)
        )
    })?;
    let tag = v.get(0).and_then(|t| t.as_u64());
    match (tag, v.get(1)) {
        (Some(0), Some(value)) => Ok(value.clone()),
        (Some(2), Some(message)) => Err(match message.as_str() {
            Some(text) if !text.is_empty() => format!("页面脚本抛出异常: {text}"),
            // A thrown non-Error (object, number) — its JSON text is the message.
            _ => format!("页面脚本抛出异常: {message}"),
        }),
        (Some(4), Some(message)) => Err(format!("页面脚本的返回值无法序列化为 JSON: {message}")),
        _ => Err(format!(
            "页面脚本未能执行（脚本语法错误，或页面正在跳转）: {}",
            crate::truncate_utf8(raw, 80)
        )),
    }
}

/// Whether a raw result is the engine's "nothing ran" answer: a bare `null`
/// with no envelope around it.
fn is_dead_result(raw: &str) -> bool {
    let raw = raw.trim();
    raw.is_empty()
        || serde_json::from_str::<serde_json::Value>(raw)
            .map(|v| v.is_null())
            .unwrap_or(false)
}

/// Run a script on a webview and hand back the raw `ExecuteScript` answer.
async fn eval_raw(webview: &Webview, script: &str) -> Result<String, String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    // parking_lot (sync, non-tokio) because the eval callback is sync.
    let tx = std::sync::Arc::new(parking_lot::Mutex::new(Some(tx)));
    let tx_clone = tx.clone();
    webview
        .eval_with_callback(script.to_string(), move |result: String| {
            if let Some(sender) = tx_clone.lock().take() {
                let _ = sender.send(result);
            }
        })
        .map_err(|e| e.to_string())?;
    tokio::time::timeout(std::time::Duration::from_secs(10), rx)
        .await
        .map_err(|_| "eval timed out".to_string())?
        .map_err(|e| e.to_string())
}

/// Run host-injected user `code` on a webview and return its NATIVE JS value
/// as parsed JSON (`Value::Object` / `Array` / `String` / `Number` / `Bool` /
/// `Null`), never a JSON-stringified string.
///
/// - A single expression (`1 + 2`, `window.__xbr.targetInfo("3")`, an object
///   literal wrapped in parens) returns its value directly.
/// - Non-expression code (statements or `;`-separated expressions that cannot
///   compile as one parenthesized expression) runs as a function BODY:
///   explicit `return` returns its value, top-level `var` stays local to that
///   call, and state that must survive across calls belongs on `window`
///   (`window.myState = ...`).
/// - Exceptions, syntax errors in both forms, and values that cannot be
///   serialized to JSON return `Err(String)` (never a fake `Ok` result).
/// - No `window.eval` / `eval` / `Function` constructor is used: the code runs
///   as host-injected script and is exempt from page CSP `script-src`.
/// - The first attempt marks the call in the bridge's closure ring BEFORE
///   running, so code whose side effects ran but whose value was unserializable
///   is never executed a second time by the statement-form retry.
pub(crate) async fn eval_user_code(
    webview: &Webview,
    code: &str,
) -> Result<serde_json::Value, String> {
    let marker = uuid::Uuid::new_v4().simple().to_string();
    let raw = eval_raw(webview, &wrap_script(code, &marker)).await?;
    if !is_dead_result(&raw) {
        return decode_script_result(&raw);
    }
    let raw = eval_raw(webview, &wrap_script_statements(code, &marker)).await?;
    decode_script_result(&raw)
}

/// Run a JS expression/bridge call on a webview and return its native value as
/// JSON. Same transport and semantics as [`eval_user_code`]; retained as the
/// historical name used by bridge callers.
pub(crate) async fn eval_webview(
    webview: &Webview,
    expr: &str,
) -> Result<serde_json::Value, String> {
    eval_user_code(webview, expr).await
}

/// Unwrap one JSON-stringification layer. WebView2 serializes a script's
/// STRING result as a JSON string, so `window.__xbr.f()`
/// comes back as `Value::String` containing the encoded JSON. Callers that
/// expect an OBJECT (extract/get_state/…) must unwrap once — `.get("text")`
/// on the wrapped string is always None and silently returned ""/empty.
pub(crate) fn unwrap_json_string(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::String(s) => {
            serde_json::from_str::<serde_json::Value>(&s).unwrap_or(serde_json::Value::String(s))
        }
        other => other,
    }
}

/// Evaluate an expression that RETURNS A PROMISE, then poll for its result.
///
/// WebView2's `ExecuteScript` does NOT await Promises — a script ending in a
/// pending promise serializes to the literal JSON `"{}"`, so the old
/// `.then(r => JSON.stringify(r))` pattern silently returned empty objects.
/// The promise's outcome is stashed in a slot of the bridge's private slot
/// store (`setSlot` / `getSlot` / `clearSlot` in agent_bridge.js) and polled
/// until set (or the deadline passes). `promise_expr` must be a JS expression
/// evaluating to a Promise, e.g. `window.__xbr.waitForLoad(10000)`.
///
/// This is the ACTION flavour: the promise has side effects in the page
/// (`dismissOverlay`, `intentSearch`), so it is armed exactly once, never
/// re-run, and nothing can abort the poll. The wait primitives use
/// [`eval_promise_poll_wait`].
pub(crate) async fn eval_promise_poll(
    webview: &Webview,
    promise_expr: &str,
    timeout_ms: u64,
) -> Result<serde_json::Value, String> {
    poll_promise(webview, promise_expr, timeout_ms, PollMode::Action, || {
        false
    })
    .await
}

/// [`eval_promise_poll`] for the WAIT primitives (`waitForLoad`,
/// `waitForSelector`, `waitForText`, `waitForNetworkIdle`, `findElement`):
///
/// - **stop-responsive**: `cancelled` is polled on every 100ms tick; a `true`
///   ends the wait right there with [`poll_cancelled_result`] instead of
///   sitting out the whole timeout after the user pressed "stop".
/// - **navigation-proof**: a wait armed on document A is re-armed on document
///   B when the page navigates mid-wait. The slot store is per document (the
///   bridge re-runs on every page), so before this the promise settled into a
///   document that was gone and the poll read "pending" until it timed out —
///   `click → wait_for_load` failed on every navigation slower than the click
///   probe.
///
/// Actions must NOT use this flavour: re-arming would run them twice.
pub(crate) async fn eval_promise_poll_wait(
    webview: &Webview,
    promise_expr: &str,
    timeout_ms: u64,
    cancelled: impl Fn() -> bool,
) -> Result<serde_json::Value, String> {
    poll_promise(webview, promise_expr, timeout_ms, PollMode::Wait, cancelled).await
}

/// What [`eval_promise_poll_wait`] returns when the stop flag interrupted the
/// wait. `error` is set as well on purpose: a caller that only knows about the
/// `error` envelope must still report a failure, never a satisfied wait.
pub(crate) fn poll_cancelled_result() -> serde_json::Value {
    serde_json::json!({ "cancelled": true, "error": "cancelled by user" })
}

/// [`eval_promise_poll`] for an action whose SUCCESS may be the document
/// going away — `intentSearch`: a search form without page script is
/// submitted natively (see `submitPlainForm` in agent_bridge.js), and the
/// page leaves before the promise can settle. Armed once like an action
/// (never re-run on the next page). Document change ALONE is NOT proof
/// (R-058): only the FIRST observed document change is considered, and only
/// when its URL matches the form `action` + expected GET query (`method=get`),
/// POST action URL, or a same-origin POST 303 PRG result carrying the expected
/// query token does it return [`poll_navigated_result`]. Once an
/// unrelated/unproven document change occurs, later document changes never
/// confirm the submit and the poll ends at the deadline with `Err`.
pub(crate) async fn eval_promise_poll_submit(
    webview: &Webview,
    promise_expr: &str,
    timeout_ms: u64,
) -> Result<serde_json::Value, String> {
    poll_promise(webview, promise_expr, timeout_ms, PollMode::Submit, || {
        false
    })
    .await
}

/// What [`eval_promise_poll_submit`] returns when the armed document went
/// away AND the new document's URL is proven to match the submitted form's
/// action (R-058) — never merely because `docId` changed.
pub(crate) fn poll_navigated_result() -> serde_json::Value {
    serde_json::json!({ "ok": true, "navigated": true })
}

/// One-shot pre-arm context for `PollMode::Submit` (R-058): the armed
/// document's `href` and the search box's form `action` URL (using the EXACT
/// same search-box selector priority, `visible` computed-style/rect rules and
/// `isDisabled` + disabled-fieldset rules as bridge `intentSearch`'s
/// `intentSearchFindBox`), plus `method` and `queryName`. Form `action` uses
/// the `form.action` IDL getter (already resolved against `document.baseURI`
/// including `<base href>`) and `form.method` IDL. Captured BEFORE
/// `intentSearch` runs its 150ms timer and before native form submission.
const SUBMIT_CONTEXT_SCRIPT: &str = r#"(function(){
  var out = { href: "", actions: [], method: "get", queryName: "", boxId: "" };
  try { out.href = String(location.href); } catch (e) {}
  function styleHidden(st) {
    if (!st) return true;
    if (st.display === "none" || st.visibility === "hidden") return true;
    var op = st.opacity;
    return op !== "" && op !== undefined && op !== null && Number(op) === 0;
  }
  function isVisibleEl(el) {
    if (!el || !el.isConnected) return false;
    var rs = el.getBoundingClientRect();
    if (rs.width === 0 || rs.height === 0) return false;
    var w = el.ownerDocument.defaultView;
    if (!w) return false;
    if (styleHidden(w.getComputedStyle(el))) return false;
    var p = el.parentElement || (el.getRootNode && el.getRootNode().host) || null;
    while (p) {
      var pw = p.ownerDocument && p.ownerDocument.defaultView ? p.ownerDocument.defaultView : w;
      if (styleHidden(pw.getComputedStyle(p))) return false;
      if (p === el.ownerDocument.documentElement) break;
      p = p.parentElement || (p.getRootNode && p.getRootNode().host) || null;
    }
    var fr = w.frameElement;
    while (fr) {
      var frs = fr.getBoundingClientRect();
      if (frs.width === 0 || frs.height === 0) return false;
      var fw = fr.ownerDocument.defaultView;
      if (styleHidden(fw.getComputedStyle(fr))) return false;
      var fp = fr.parentElement;
      while (fp) {
        if (styleHidden(fw.getComputedStyle(fp))) return false;
        if (fp === fr.ownerDocument.documentElement) break;
        fp = fp.parentElement || (fp.getRootNode && fp.getRootNode().host) || null;
      }
      fr = fw.frameElement;
    }
    return true;
  }
  function inDisabledFieldset(el) {
    var p = el && el.parentElement;
    while (p) {
      if (p.tagName === "FIELDSET" && (p.disabled || p.getAttribute("disabled") !== null)) {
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
  function isDisabledEl(el) {
    if (!el || el.nodeType !== 1) return false;
    var cssChecked = false;
    try {
      if (el.matches) {
        cssChecked = true;
        if (el.matches(":disabled")) return true;
      }
    } catch (e) {}
    if (el.getAttribute("aria-disabled") === "true") return true;
    if (inDisabledFieldset(el)) return true;
    var tag = el.tagName;
    if (tag === "OPTION") {
      var op = el.parentElement;
      if (op && op.tagName === "OPTGROUP" && (op.disabled || op.getAttribute("disabled") !== null)) return true;
    }
    if (!cssChecked) {
      var q = el.parentElement;
      while (q) {
        if ((q.tagName === "OPTGROUP" || q.tagName === "FIELDSET") &&
            (q.disabled || q.getAttribute("disabled") !== null)) return true;
        q = q.parentElement;
      }
    }
    return false;
  }
  var sels = [
    'input[type="search"]',
    '[role="searchbox"]',
    'form[role="search"] input:not([type="hidden"])',
    'input[name*="search" i]',
    'input[id*="search" i]',
    'input[placeholder*="search" i]',
    'input[aria-label*="search" i]',
    'input[placeholder*="搜索" i]',
    'input[aria-label*="搜索" i]'
  ];
  var box = null;
  for (var i = 0; i < sels.length && !box; i++) {
    var nodes;
    try { nodes = document.querySelectorAll(sels[i]); } catch (e) { continue; }
    for (var j = 0; j < nodes.length; j++) {
      var n = nodes[j];
      try {
        if (isVisibleEl(n) && !isDisabledEl(n)) { box = n; break; }
      } catch (e) {}
    }
  }
  if (box) {
    try { out.queryName = String(box.getAttribute("name") || ""); } catch (e) {}
    try { out.boxId = box.id ? String(box.id) : ""; } catch (e) {}
    if (box.form) {
      try { out.method = String(box.form.method || "get").toLowerCase(); } catch (e) {}
      try {
        // `form.action` IDL resolves against `document.baseURI` (<base href>).
        var rawUrl = String(box.form.action || "");
        var u = new URL(rawUrl || document.baseURI || location.href, document.baseURI || location.href);
        if (u.protocol === "http:" || u.protocol === "https:") { out.actions.push(u.href); }
      } catch (e) {}
    }
  }
  return out;
})()"#;

/// Location-only probe evaluated on the NEW document when `docId` changed
/// during `PollMode::Submit`. Exact string matched by test doubles.
const SUBMIT_LOCATION_SCRIPT: &str = "location.href";

#[derive(Debug, Clone, PartialEq, Eq)]
struct SubmitNavContext {
    before_href: String,
    expected_actions: Vec<String>,
    /// `"get"` (default) or `"post"` from `form.method` IDL.
    method: String,
    /// `name` attribute of the chosen search box (form submission key).
    query_name: String,
    /// Expected query value, parsed from the `intentSearch(<q>)` argument by
    /// the host (never from a page-controlled pre-fill DOM value).
    query_value: Option<String>,
}

fn parse_submit_context(v: &serde_json::Value) -> Option<SubmitNavContext> {
    let obj = v.as_object()?;
    let before_href = obj.get("href")?.as_str()?.to_string();
    if before_href.is_empty() {
        return None;
    }
    let expected_actions = obj
        .get("actions")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .take(16)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let method = obj
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or("get")
        .trim()
        .to_ascii_lowercase();
    let method = if method.is_empty() {
        "get".into()
    } else {
        method
    };
    let query_name = obj
        .get("queryName")
        .and_then(|q| q.as_str())
        .unwrap_or("")
        .to_string();
    Some(SubmitNavContext {
        before_href,
        expected_actions,
        method,
        query_name,
        query_value: None,
    })
}

/// Extract `<query>` from `window.__xbr.intentSearch(<json-string>)` built by
/// `search_page` (`interaction.rs`), so GET confirmation checks the ACTUAL
/// submitted query token without re-slicing untrusted JS expressions.
fn extract_intent_search_query(promise_expr: &str) -> Option<String> {
    let trimmed = promise_expr.trim();
    let inner = trimmed
        .strip_prefix("window.__xbr.intentSearch(")?
        .strip_suffix(")")?;
    serde_json::from_str::<String>(inner.trim()).ok()
}

/// Expected search query parameter check on `after`:
/// - named box (`query_name` non-empty): URL query must contain that key with a
///   non-empty value matching `query_value` when known (decoded `query_pairs`
///   handles `+` ↔ space and `%XX`), else any non-empty value;
/// - nameless box: at least one non-empty query parameter must exist (a bare
///   `/search` action path with no query can never prove a search).
fn submit_query_matches(after: &url::Url, expected: &SubmitNavContext) -> bool {
    if expected.query_name.is_empty() {
        return after.query_pairs().any(|(_, v)| !v.is_empty());
    }
    // Compare against the UNTRIMMED submitted value when available: search for
    // `" foo "` submits `" foo "` in query pairs, so do not silently trim away
    // spaces that `query_pairs` decoded faithfully.
    let exact_q = expected
        .query_value
        .as_deref()
        .filter(|q| !q.trim().is_empty());
    after.query_pairs().any(|(k, v)| {
        if k != expected.query_name.as_str() {
            return false;
        }
        match exact_q {
            Some(qv) => v == qv,
            None => !v.is_empty(),
        }
    })
}

/// Pure R-058 success criterion for a document disappearing mid-submit
/// (`submit_navigation_matches`): the new URL must be http(s), and
/// - GET (`method != "post"`): differ from `before_href`, match an expected form
///   `action` origin+path, AND satisfy `submit_query_matches` (not merely
///   origin+path — `?other=1` or missing query never proves the search).
/// - POST: match an expected form `action` origin+path (POST fields travel in
///   the request body, so the URL need not repeat them); `after == before` is
///   allowed for self-posting forms because we are only consulted when the
///   document id already changed (a new document committed).
fn submit_navigation_matches(url: &str, expected: &SubmitNavContext) -> bool {
    let (Ok(before), Ok(after)) = (url::Url::parse(&expected.before_href), url::Url::parse(url))
    else {
        return false;
    };
    if !matches!(after.scheme(), "http" | "https") {
        return false;
    }
    let action_match = expected.expected_actions.iter().any(|action| {
        url::Url::parse(action)
            .ok()
            .is_some_and(|u| u.origin() == after.origin() && u.path() == after.path())
    });
    if !action_match {
        return false;
    }
    if expected.method == "post" {
        return true;
    }
    after != before && submit_query_matches(&after, expected)
}

/// POST Post/Redirect/Get (303 PRG) target match for the FIRST observable
/// document change after submission: server 303 responses never commit an
/// intermediate document at `/do-search`, so the first document we observe is
/// already `/results?q=...`. Require same origin as a form action AND the
/// expected non-empty query token (`?q=...`) so an unrelated same-origin hop
/// cannot masquerade as PRG. Later hops after an unrelated document change are
/// NEVER evaluated (the caller locks out matching once `saw_unproven_doc_change`).
fn submit_post_prg_matches(url: &str, expected: &SubmitNavContext) -> bool {
    if expected.method != "post" {
        return false;
    }
    let Ok(after) = url::Url::parse(url) else {
        return false;
    };
    if !matches!(after.scheme(), "http" | "https") {
        return false;
    }
    let origin_ok = expected.expected_actions.iter().any(|action| {
        url::Url::parse(action)
            .ok()
            .is_some_and(|u| u.origin() == after.origin())
    });
    if !origin_ok {
        return false;
    }
    if expected.query_name.is_empty() {
        true
    } else {
        submit_query_matches(&after, expected)
    }
}

/// Consecutive failed evals a wait rides out before giving up. During the
/// commit window of a navigation there is no script context to run in and a
/// wait must not die on that — but a genuinely missing bridge must not spin
/// until the deadline either.
const POLL_MAX_EVAL_FAILURES: u32 = 50;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PollMode {
    /// Armed exactly once, fail-fast, no stop checks (actions, legacy callers).
    Action,
    /// Re-armed across navigations, rides out eval failures, abortable.
    Wait,
    /// Armed once like `Action`; the armed document disappearing WITH a
    /// URL proven to match the form action is the outcome (R-058). Rides out
    /// eval failures like `Wait` — the commit window of a real navigation has
    /// no script context.
    Submit,
}

/// Script that ARMS a wait: delegates slot creation, promise evaluation and
/// settlement to the bridge's FROZEN `armSlot` closure helper (snapshotted
/// `Promise.prototype.then` invoked via a bound native `call`), and returns
/// the bridge's per-document id.
///
/// Never chains `.then` / `.catch` in page-side wrapper code and never looks up
/// global `Promise`: a page overriding `window.Promise`,
/// `Promise.prototype.then` or the promise instance's own `then` property
/// cannot invoke our callbacks or forge a slot value. Passes a zero-arg
/// factory closure so even a synchronous throw inside `promise_expr` is caught
/// and stored as an error envelope by `armSlot`. The whole setup is one
/// expression returning `docId`.
pub(crate) fn promise_poll_setup(slot: &str, promise_expr: &str) -> String {
    let slot_lit = js_string(slot);
    render_wrapper_template(
        "promise_poll_setup",
        &[("{slot_lit}", &slot_lit), ("{script}", promise_expr)],
    )
}

/// Script that READS a wait slot: `[docId, value]`, the value being `null`
/// while the promise is still pending — a raw JS `null` is exactly the "keep
/// waiting" condition of the poll loop. The settled side is an ENVELOPE
/// object (`{ _xbrDone, value }`), which keeps a promise that resolved to
/// `undefined`/`null`/`false` distinct from "not settled" (and avoids the
/// double-encoding trap of stringifying the payload).
pub(crate) fn promise_poll_read(slot: &str) -> String {
    let slot_lit = js_string(slot);
    render_wrapper_template("promise_poll_read", &[("{slot_lit}", &slot_lit)])
}

/// Script that drops a wait slot — waits are frequent, and without this they
/// would sit in the page's store for its whole lifetime. An expression too,
/// so it runs in `eval_webview`'s first attempt.
pub(crate) fn promise_poll_clear(slot: &str) -> String {
    let slot_lit = js_string(slot);
    render_wrapper_template("promise_poll_clear", &[("{slot_lit}", &slot_lit)])
}

async fn poll_promise(
    webview: &Webview,
    promise_expr: &str,
    timeout_ms: u64,
    mode: PollMode,
    cancelled: impl Fn() -> bool,
) -> Result<serde_json::Value, String> {
    poll_promise_with(
        promise_expr,
        timeout_ms,
        mode,
        cancelled,
        |script: String| {
            let wv = webview.clone();
            async move { eval_webview(&wv, &script).await }
        },
    )
    .await
}

/// The poll loop, generic over how a script reaches the page — the production
/// adapter is [`eval_webview`]; the tests drive it with a page double.
async fn poll_promise_with<C, E, F>(
    promise_expr: &str,
    timeout_ms: u64,
    mode: PollMode,
    mut cancelled: C,
    mut eval: E,
) -> Result<serde_json::Value, String>
where
    C: FnMut() -> bool,
    E: FnMut(String) -> F,
    F: std::future::Future<Output = Result<serde_json::Value, String>>,
{
    // Per-waiter slot name: concurrent waiters (an MCP session alongside a UI
    // agent run, two chat turns) used to share one slot and overwrite each
    // other's results — one run could consume the other's "found"/"loaded"
    // outcome. A unique slot per call isolates them. The name is embedded as
    // a JSON STRING LITERAL (never spliced into other text): an old
    // `setup.replace("_waitSlot", slot)` rewrote the whole script including
    // any selector the caller embedded.
    let slot = format!("_waitSlot_{}", uuid::Uuid::new_v4().simple());
    let setup = promise_poll_setup(&slot, promise_expr);
    let read = promise_poll_read(&slot);
    let clear = promise_poll_clear(&slot);
    // R-058: capture `before_href` and expected form action BEFORE arming
    // `intentSearch`. If context capture fails, Submit still runs and can
    // return the action's own settled promise value, but document-disappearance
    // success can never be claimed without proven URL/action match (fail closed).
    let submit_ctx: Option<SubmitNavContext> = if mode == PollMode::Submit {
        let mut ctx = match eval(SUBMIT_CONTEXT_SCRIPT.to_string()).await {
            Ok(v) => parse_submit_context(&v),
            Err(_) => None,
        };
        if let Some(c) = ctx.as_mut() {
            c.query_value = extract_intent_search_query(promise_expr);
        }
        ctx
    } else {
        None
    };
    let mut saw_unproven_doc_change = false;
    // tokio::time::Instant (not std) so tests can fast-forward the poll ticks.
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_millis(timeout_ms.saturating_add(4000));
    // The document the current arm lives on (the bridge's per-document id);
    // None = not armed. Action mode arms exactly once and then keeps its first
    // value for the whole poll, whatever the page does afterwards.
    let mut armed_doc: Option<String> = None;
    let mut failures: u32 = 0;
    loop {
        // Cancellation lives at the VERY TOP of the loop so NO branch
        // (`!same_doc` re-arm included) can skip it (H06). The deadline check
        // runs AFTER the tick's read: a promise that settled before the
        // deadline must still be returned by that read even if the sleep
        // crossed the deadline boundary.
        if mode == PollMode::Wait && cancelled() {
            let _ = eval(clear.clone()).await;
            return Ok(poll_cancelled_result());
        }
        'tick: {
            if armed_doc.is_none() {
                match eval(setup.clone()).await {
                    Ok(v) => {
                        armed_doc = Some(v.as_str().unwrap_or("").to_string());
                        failures = 0;
                    }
                    Err(e) => {
                        if mode == PollMode::Action {
                            return Err(e);
                        }
                        failures += 1;
                        if failures >= POLL_MAX_EVAL_FAILURES
                            || tokio::time::Instant::now() > deadline
                        {
                            return Err(e);
                        }
                        // Slot is not armed: skip straight to the shared sleep.
                        break 'tick;
                    }
                }
            }
            if let Some(current) = armed_doc.clone() {
                match eval(read.clone()).await {
                    Ok(v) => {
                        failures = 0;
                        let doc = v.get(0).and_then(|d| d.as_str()).unwrap_or("");
                        let settled = v.get(1).cloned().unwrap_or(serde_json::Value::Null);
                        let same_doc = mode == PollMode::Action || doc == current;
                        if !same_doc {
                            // The page navigated: the armed promise belongs to a
                            // document that no longer exists.
                            if mode == PollMode::Submit {
                                // R-058 + Bug #5: ONLY the FIRST observed
                                // document change can prove this submission
                                // (its form-action + query, or a POST direct
                                // target / first-hop 303 PRG with the query
                                // token). Once an unrelated/unproven document
                                // change was observed, NEVER accept any later
                                // document (e.g. user clicking `/search`
                                // links or later action-path URLs) for the
                                // remaining timeout window.
                                if !saw_unproven_doc_change {
                                    match eval(SUBMIT_LOCATION_SCRIPT.to_string()).await {
                                        Ok(loc_v) => {
                                            let after_href = loc_v.as_str().unwrap_or("");
                                            let proven = submit_ctx.as_ref().is_some_and(|ctx| {
                                                submit_navigation_matches(after_href, ctx)
                                                    || submit_post_prg_matches(after_href, ctx)
                                            });
                                            if proven {
                                                return Ok(poll_navigated_result());
                                            }
                                            saw_unproven_doc_change = true;
                                        }
                                        Err(_) => {
                                            // Commit window still has no script
                                            // context: retry `location.href` on
                                            // the next tick without marking this
                                            // document unrelated yet.
                                        }
                                    }
                                }
                                // NEVER re-arm the action on the new page
                                // (`armed_doc` stays Some(current)); reach the
                                // shared paced sleep + deadline check, which
                                // returns explicit unconfirmed Err when
                                // `saw_unproven_doc_change` is set.
                                break 'tick;
                            }
                            // Re-arm on the new document on the NEXT tick (Wait
                            // mode only — pure wait re-arm, never an action).
                            // Fall through to the bottom sleep — NEVER a bare
                            // `continue`, which formed an un-slept IPC busy loop
                            // on continuously reloading pages (H06).
                            armed_doc = None;
                            break 'tick;
                        }
                        if settled != serde_json::Value::Null {
                            // Unwrap the envelope; a late promise resolution
                            // re-creating the (now cleared) slot is harmless.
                            let _ = eval(clear.clone()).await;
                            return Ok(settled
                                .get("value")
                                .cloned()
                                .unwrap_or(serde_json::Value::Null));
                        }
                    }
                    Err(e) => {
                        if mode == PollMode::Action {
                            return Err(e);
                        }
                        failures += 1;
                        if failures >= POLL_MAX_EVAL_FAILURES
                            || tokio::time::Instant::now() > deadline
                        {
                            return Err(e);
                        }
                    }
                }
            }
        }
        // Every branch (including `!same_doc` re-arm) reaches this deadline
        // check and the shared 100ms sleep — no branch can `continue` past them.
        if tokio::time::Instant::now() > deadline {
            let _ = eval(clear.clone()).await;
            if mode == PollMode::Submit && saw_unproven_doc_change {
                // Explicit Err so Tauri `search_page` AND agent/MCP tool callers
                // (`.await?`) both treat this unproven navigation as failure.
                return Err(
                    "搜索提交未确认（submit navigation unconfirmed）：页面离开了提交前文档，但当前 URL 未能与预期表单 action 匹配"
                        .to_string(),
                );
            }
            return Ok(serde_json::json!({ "error": "timed out waiting for async result" }));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

// --- real-input gating ------------------------------------------------------

/// Why OS-level (real mouse/keyboard) input must NOT be sent right now: a
/// chrome-rendered modal overlay (settings / library / about) is open. Returns
/// None when the page content is on screen.
///
/// `set_content_hidden(true)` parks EVERY tab webview off-screen and paints
/// the overlay over the content rect in the main webview. Real input lands on
/// whatever is at the computed screen point, so without this check the
/// click/hover fallback of the probe sequences — and every `typeText` /
/// `pressKey` — would act on the overlay's own buttons (a "clear history" or
/// "delete" control sitting where the page element used to be).
pub(crate) fn content_hidden_blocker(state: &WebviewManager) -> Option<String> {
    state.content_hidden().then(|| {
        "浏览器弹层（设置 / 书签库 / 关于）正打开，页面内容已被移出屏幕 — 已中止真实输入，避免误操作弹层"
            .to_string()
    })
}

/// [`content_hidden_blocker`] plus the active-tab requirement: real input can
/// only target the ACTIVE tab (background tabs are parked off-screen, and
/// keystrokes go to whatever webview is focused).
pub(crate) fn real_input_blocker(state: &WebviewManager, tab_id: &str) -> Option<String> {
    content_hidden_blocker(state).or_else(|| {
        (state.active_id().as_deref() != Some(tab_id)).then(|| {
            format!(
                "只能向当前活动标签页发送真实输入（目标标签页 {} 不是活动页）",
                tab_id
            )
        })
    })
}

/// Click an element and probe its effects: the bridge's click() is synchronous
/// (eval_with_callback can't await promises), so we wait 300ms after a
/// successful click and merge the probe result (urlChanged/targetGone/
/// domChanged/stateChanged) into the returned value. The model uses these
/// hints to confirm the click actually took effect instead of blindly
/// re-clicking.
///
/// When the synthetic click has NO observable effect, retry once with a REAL
/// OS-level click at the element center — some sites (login/banking) ignore
/// untrusted synthetic events but respond to real input. The retry only runs
/// on the ACTIVE tab: real input lands in the foreground window, and a
/// background tab would make us click whatever the user is looking at.
fn click_probe_tracked(p: &serde_json::Value) -> bool {
    p.get("tracked").and_then(|v| v.as_bool()).unwrap_or(true)
}

fn click_probe_effect(p: &serde_json::Value) -> bool {
    // Bridge `clickProbe` returns `targetDomChanged` (target subtree + shallow
    // sibling counter/menu mutations, excluding body/html/ancestor churn and
    // other controls) alongside window-level `domChanged`. When present, ONLY
    // `targetDomChanged` counts as DOM effect — unrelated window toasts/DOM
    // churn must not suppress real-click fallback. Legacy payloads without
    // `targetDomChanged` keep `domChanged` fallback. `tracked` gate unchanged.
    let dom_effect = match p.get("targetDomChanged") {
        Some(v) => v.as_bool().unwrap_or(false),
        None => p
            .get("domChanged")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    };
    p.get("urlChanged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || p.get("targetGone")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        || (click_probe_tracked(p) && dom_effect)
        || p.get("stateChanged")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
}

pub(crate) async fn click_with_probe(
    state: &WebviewManager,
    webview: &Webview,
    tab_id: &str,
    eid: &str,
) -> Result<serde_json::Value, String> {
    click_with_probe_cancellable(state, webview, tab_id, eid, || false).await
}

/// Result envelope when [`click_with_probe_cancellable`] observes its cancel
/// flag. Carries `ok:false`, `cancelled:true` and a non-empty `error` so both
/// shape-checking callers and `error`/`ok` action-checked callers treat it as
/// stopped rather than a completed click.
pub(crate) fn click_cancelled_result() -> serde_json::Value {
    serde_json::json!({ "ok": false, "cancelled": true, "error": "已取消" })
}

/// Sleep up to `ms` in ≤50ms slices checking `cancelled`, returning `true` when
/// cancelled before the full duration elapsed. Short slices (rather than one
/// long sleep or a `select!` that drops the timer) keep stop latency under 50ms
/// for every probe wait.
async fn click_sleep_cancellable<C>(cancelled: &std::sync::Arc<C>, ms: u64) -> bool
where
    C: Fn() -> bool + Send + Sync + 'static,
{
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(ms);
    loop {
        if cancelled() {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let slice = (deadline - now).min(std::time::Duration::from_millis(50));
        tokio::time::sleep(slice).await;
    }
}

/// [`click_with_probe`] with cooperative cancellation (`M31`): every retry
/// round, effect-probe loop, sleep slice, `eval` round and — critically — the
/// `blocking_input` closure itself right before `mouse_click_at` check
/// `cancelled()`. Once `cancelled()` is true no further click eval or OS mouse
/// click is dispatched, and the future resolves immediately with
/// [`click_cancelled_result`].
pub(crate) async fn click_with_probe_cancellable<C>(
    state: &WebviewManager,
    webview: &Webview,
    tab_id: &str,
    eid: &str,
    cancelled: C,
) -> Result<serde_json::Value, String>
where
    C: Fn() -> bool + Send + Sync + 'static,
{
    let cancelled = std::sync::Arc::new(cancelled);
    fn unwrap(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::String(s) => {
                serde_json::from_str::<serde_json::Value>(s).unwrap_or_else(|_| v.clone())
            }
            _ => v.clone(),
        }
    }
    if cancelled() {
        return Ok(click_cancelled_result());
    }
    let click_expr = format!("window.__xbr.click({})", eid);
    let probe_expr = format!("window.__xbr.clickProbe({})", eid);
    // Pre-action wait (Playwright-style auto-wait), cancellable at every tick.
    let mut r = unwrap(&eval_webview(webview, &click_expr).await?);
    let mut waited = 0u64;
    while !r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        if cancelled() {
            return Ok(click_cancelled_result());
        }
        let err = r.get("error").and_then(|v| v.as_str()).unwrap_or("");
        let retryable =
            err.contains("not found") || err.contains("disabled") || err.contains("covered");
        if !retryable || waited >= 2000 {
            return Ok(r);
        }
        if click_sleep_cancellable(&cancelled, 150).await || cancelled() {
            return Ok(click_cancelled_result());
        }
        waited += 150;
        r = unwrap(&eval_webview(webview, &click_expr).await?);
    }
    // Adaptive effect probe: check at 300ms, then poll every 250ms up to 1500ms
    // total (see click_with_probe docs for why `focused` is not an effect).
    let tracked = |p: &serde_json::Value| click_probe_tracked(p);
    let probe = |p: &serde_json::Value| click_probe_effect(p);
    if click_sleep_cancellable(&cancelled, 300).await || cancelled() {
        return Ok(click_cancelled_result());
    }
    let mut p = unwrap(&eval_webview(webview, &probe_expr).await?);
    let mut probed = 300u64;
    while !probe(&p) && tracked(&p) && probed < 1500 {
        if click_sleep_cancellable(&cancelled, 250).await || cancelled() {
            return Ok(click_cancelled_result());
        }
        probed += 250;
        p = unwrap(&eval_webview(webview, &probe_expr).await?);
    }
    // Only escalate to a REAL OS click when the DOM tracker actually ran AND we
    // are still not cancelled.
    if cancelled() {
        return Ok(click_cancelled_result());
    }
    if !probe(&p) && tracked(&p) && real_input_blocker(state, tab_id).is_none() {
        let c = unwrap(
            &eval_webview(webview, &format!("window.__xbr.elementCenter({})", eid))
                .await
                .unwrap_or_default(),
        );
        if let (Some(cx), Some(cy)) = (
            c.get("x").and_then(|v| v.as_f64()),
            c.get("y").and_then(|v| v.as_f64()),
        ) {
            if cancelled() {
                return Ok(click_cancelled_result());
            }
            if let Ok((sx, sy)) =
                crate::agent::input::viewport_to_screen(state, webview, tab_id, cx, cy).await
            {
                if cancelled() {
                    return Ok(click_cancelled_result());
                }
                let wv2 = webview.clone();
                let stop_in_blocking = cancelled.clone();
                let real_result = crate::agent::input::blocking_input(move || {
                    if stop_in_blocking() {
                        return Err("已取消".to_string());
                    }
                    crate::agent::input::ensure_foreground(&wv2)?;
                    // Last-moment check on the blocking thread itself: between
                    // `ensure_foreground` and the physical click a Stop may have
                    // landed — never click after cancellation (M31).
                    if stop_in_blocking() {
                        return Err("已取消".to_string());
                    }
                    crate::agent::input::mouse_click_at(sx, sy, "left")
                })
                .await;
                if cancelled() {
                    return Ok(click_cancelled_result());
                }
                if real_result.is_ok() {
                    if click_sleep_cancellable(&cancelled, 300).await || cancelled() {
                        return Ok(click_cancelled_result());
                    }
                    p = unwrap(&eval_webview(webview, &probe_expr).await?);
                    let mut probed = 300u64;
                    while !probe(&p) && probed < 1500 {
                        if click_sleep_cancellable(&cancelled, 250).await || cancelled() {
                            return Ok(click_cancelled_result());
                        }
                        probed += 250;
                        p = unwrap(&eval_webview(webview, &probe_expr).await?);
                    }
                    if let Some(o) = p.as_object_mut() {
                        o.insert("method".into(), serde_json::json!("real"));
                    }
                }
            }
        }
    }
    if let (Some(mut obj), Some(probe)) = (r.as_object().cloned(), p.as_object().cloned()) {
        for (k, v) in probe {
            obj.insert(k, v);
        }
        return Ok(serde_json::Value::Object(obj));
    }
    Ok(r)
}

fn mark_key_probe_failed(obj: &mut serde_json::Map<String, serde_json::Value>, msg: String) {
    obj.insert("tracked".into(), serde_json::Value::Bool(false));
    obj.insert("probeError".into(), serde_json::Value::String(msg.clone()));
    // Interop with `press_key_reaction_text`: the interaction layer treats a
    // non-empty `error` as probe failure ("效果未知（探针失败…）"), so surface
    // the failure there TOO unless `r` already carried a meaningful error —
    // never overwrite an original non-empty error message.
    let has_original_error = match obj.get("error") {
        Some(serde_json::Value::String(s)) => !s.trim().is_empty(),
        Some(serde_json::Value::Null) | None => false,
        Some(_) => true,
    };
    if !has_original_error {
        obj.insert("error".into(), serde_json::Value::String(msg));
    }
}

/// Pure merge of `pressKey` result `r` and the `keyProbe` outcome (R-084).
/// - `Err`: keep `r` intact and add `tracked:false` + `probeError` (and `error`
///   when `r` had none) — never merge an empty `{}` that looks like no change;
/// - `Ok(non-object)`: same explicit untracked/error handling;
/// - `Ok(object)`: merge probe fields as before (`tracked` from bridge kept).
fn merge_key_probe_result(
    r: &serde_json::Value,
    probe: Result<serde_json::Value, String>,
) -> serde_json::Value {
    let Some(mut obj) = r.as_object().cloned() else {
        return r.clone();
    };
    match probe {
        Err(msg) => mark_key_probe_failed(&mut obj, msg),
        Ok(v) => match v.as_object() {
            Some(p) => {
                for (k, val) in p {
                    obj.insert(k.clone(), val.clone());
                }
            }
            None => {
                let kind = match &v {
                    serde_json::Value::Null => "null",
                    serde_json::Value::Bool(_) => "boolean",
                    serde_json::Value::Number(_) => "number",
                    serde_json::Value::String(_) => "string",
                    serde_json::Value::Array(_) => "array",
                    serde_json::Value::Object(_) => "object",
                };
                mark_key_probe_failed(
                    &mut obj,
                    format!("keyProbe returned non-object result ({kind})"),
                );
            }
        },
    }
    serde_json::Value::Object(obj)
}

/// Dispatch a key through the bridge, then probe what it observably changed.
///
/// A synthetic key event only runs what the page LISTENS for, so "pressed X"
/// was never evidence that anything happened — `press_key` used to report
/// success unconditionally. The probe adds `urlChanged` / `domChanged` after a
/// short window so callers can say "no visible change" instead; when the probe
/// itself fails or returns junk, result says `tracked:false` + `probeError`
/// instead (R-084).
///
/// Deliberately NO real-input escalation (unlike click / hover): a key's
/// effect is often invisible to the DOM (focus moves, caret and selection
/// changes, debounced handlers), so re-sending it at OS level would double the
/// input on exactly the pages that DID react. `key_press` stays the explicit
/// way to send a real key.
pub(crate) async fn press_key_with_probe(
    webview: &Webview,
    key_json: &str,
) -> Result<serde_json::Value, String> {
    fn unwrap(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::String(s) => {
                serde_json::from_str::<serde_json::Value>(s).unwrap_or_else(|_| v.clone())
            }
            _ => v.clone(),
        }
    }
    let r = unwrap(&eval_webview(webview, &format!("window.__xbr.pressKey({})", key_json)).await?);
    if r.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(r);
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let probe = eval_webview(webview, "window.__xbr.keyProbe()")
        .await
        .map(|v| unwrap(&v))
        .map_err(|e| format!("keyProbe eval failed: {e}"));
    Ok(merge_key_probe_result(&r, probe))
}

/// Hover an element and probe its effects (v9): the synthetic pointer/mouse
/// sequence is dispatched first; if nothing observable happens (no new
/// actionable elements indexed, no aria-expanded flip, no navigation) within
/// the adaptive window AND the tab is active, escalate to a REAL OS-level
/// mouse move — synthetic events can never trigger CSS `:hover`, which many
/// dropdown menus depend on.
pub(crate) async fn hover_with_probe(
    state: &WebviewManager,
    webview: &Webview,
    tab_id: &str,
    eid: &str,
) -> Result<serde_json::Value, String> {
    fn unwrap(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::String(s) => {
                serde_json::from_str::<serde_json::Value>(s).unwrap_or_else(|_| v.clone())
            }
            _ => v.clone(),
        }
    }
    let r = unwrap(&eval_webview(webview, &format!("window.__xbr.hover({})", eid)).await?);
    if r.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(r);
    }
    let probe = |p: &serde_json::Value| {
        p.get("revealed").and_then(|v| v.as_bool()).unwrap_or(false)
            || p.get("expandedChanged")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            || p.get("urlChanged")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut p =
        unwrap(&eval_webview(webview, &format!("window.__xbr.hoverProbe({}, true)", eid)).await?);
    let mut probed = 300u64;
    while !probe(&p) && probed < 1500 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        probed += 250;
        p = unwrap(
            &eval_webview(webview, &format!("window.__xbr.hoverProbe({}, true)", eid)).await?,
        );
    }
    if !probe(&p) && real_input_blocker(state, tab_id).is_none() {
        // Real-move fallback: a genuine OS pointer actually triggers CSS
        // :hover, which synthetic events structurally cannot. elementCenter
        // reports VIEWPORT coordinates → viewport_to_screen.
        let c = unwrap(
            &eval_webview(webview, &format!("window.__xbr.elementCenter({})", eid))
                .await
                .unwrap_or_default(),
        );
        if let (Some(cx), Some(cy)) = (
            c.get("x").and_then(|v| v.as_f64()),
            c.get("y").and_then(|v| v.as_f64()),
        ) {
            if let Ok((sx, sy)) =
                crate::agent::input::viewport_to_screen(state, webview, tab_id, cx, cy).await
            {
                // Blocking Win32 calls → blocking pool (see click_with_probe).
                let wv2 = webview.clone();
                let moved = crate::agent::input::blocking_input(move || {
                    crate::agent::input::ensure_foreground(&wv2)?;
                    crate::agent::input::mouse_move_to(sx, sy)
                })
                .await
                .is_ok();
                if moved {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    p = unwrap(
                        &eval_webview(webview, &format!("window.__xbr.hoverProbe({}, true)", eid))
                            .await?,
                    );
                    let mut probed = 300u64;
                    while !probe(&p) && probed < 1500 {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        probed += 250;
                        p = unwrap(
                            &eval_webview(
                                webview,
                                &format!("window.__xbr.hoverProbe({}, true)", eid),
                            )
                            .await?,
                        );
                    }
                    if let Some(o) = p.as_object_mut() {
                        o.insert("method".into(), serde_json::json!("real"));
                    }
                }
            }
        }
    }
    if let (Some(mut obj), Some(probe_obj)) = (r.as_object().cloned(), p.as_object().cloned()) {
        for (k, v) in probe_obj {
            obj.insert(k, v);
        }
        return Ok(serde_json::Value::Object(obj));
    }
    Ok(r)
}

/// Double-click with effect probe + real-input fallback (v9): mirrors
/// click_with_probe but fires two real OS clicks when the synthetic sequence
/// has no observable effect (some sites require isTrusted dblclicks).
pub(crate) async fn double_click_with_probe(
    state: &WebviewManager,
    webview: &Webview,
    tab_id: &str,
    eid: &str,
) -> Result<serde_json::Value, String> {
    fn unwrap(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::String(s) => {
                serde_json::from_str::<serde_json::Value>(s).unwrap_or_else(|_| v.clone())
            }
            _ => v.clone(),
        }
    }
    let mut r =
        unwrap(&eval_webview(webview, &format!("window.__xbr.doubleClick({})", eid)).await?);
    let mut waited = 0u64;
    while !r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let err = r.get("error").and_then(|v| v.as_str()).unwrap_or("");
        let retryable =
            err.contains("not found") || err.contains("disabled") || err.contains("covered");
        if !retryable || waited >= 2000 {
            return Ok(r);
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        waited += 150;
        r = unwrap(&eval_webview(webview, &format!("window.__xbr.doubleClick({})", eid)).await?);
    }
    let tracked = |p: &serde_json::Value| click_probe_tracked(p);
    let probe = |p: &serde_json::Value| click_probe_effect(p);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut p = unwrap(&eval_webview(webview, &format!("window.__xbr.clickProbe({})", eid)).await?);
    let mut probed = 300u64;
    while !probe(&p) && tracked(&p) && probed < 1500 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        probed += 250;
        p = unwrap(&eval_webview(webview, &format!("window.__xbr.clickProbe({})", eid)).await?);
    }
    if !probe(&p) && tracked(&p) && real_input_blocker(state, tab_id).is_none() {
        let c = unwrap(
            &eval_webview(webview, &format!("window.__xbr.elementCenter({})", eid))
                .await
                .unwrap_or_default(),
        );
        if let (Some(cx), Some(cy)) = (
            c.get("x").and_then(|v| v.as_f64()),
            c.get("y").and_then(|v| v.as_f64()),
        ) {
            if let Ok((sx, sy)) =
                crate::agent::input::viewport_to_screen(state, webview, tab_id, cx, cy).await
            {
                // Two real clicks with a short gap — how the OS delivers
                // an actual double click. Both land on the EXACT same point
                // (no per-click jitter): Windows' double-click hit-test
                // window is ~4px around the first click, so jittered
                // clicks would register as two single clicks. The whole
                // sequence (including the 60ms gap) runs on the blocking
                // pool.
                let wv2 = webview.clone();
                let ok = crate::agent::input::blocking_input(move || {
                    crate::agent::input::ensure_foreground(&wv2)?;
                    let mut ok = crate::agent::input::mouse_click_at_fixed(sx, sy, "left").is_ok();
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    ok = crate::agent::input::mouse_click_at_fixed(sx, sy, "left").is_ok() && ok;
                    Ok(ok)
                })
                .await
                .unwrap_or(false);
                if ok {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    p = unwrap(
                        &eval_webview(webview, &format!("window.__xbr.clickProbe({})", eid))
                            .await?,
                    );
                    let mut probed = 300u64;
                    while !probe(&p) && probed < 1500 {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        probed += 250;
                        p = unwrap(
                            &eval_webview(webview, &format!("window.__xbr.clickProbe({})", eid))
                                .await?,
                        );
                    }
                    if let Some(o) = p.as_object_mut() {
                        o.insert("method".into(), serde_json::json!("real"));
                    }
                }
            }
        }
    }
    if let (Some(mut obj), Some(probe_obj)) = (r.as_object().cloned(), p.as_object().cloned()) {
        for (k, v) in probe_obj {
            obj.insert(k, v);
        }
        return Ok(serde_json::Value::Object(obj));
    }
    Ok(r)
}

/// Render a value as a JS literal suitable for splicing into an expression.
pub(crate) fn as_number_or_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "''".into()),
        _ => serde_json::to_string(v).unwrap_or_else(|_| "0".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    #[test]
    fn click_probe_effect_does_not_trust_untracked_dom_flag_but_keeps_direct_signals() {
        let untracked = json!({ "tracked": false, "domChanged": true });
        assert!(!click_probe_effect(&untracked));
        assert!(!click_probe_tracked(&untracked));
        let tracked = json!({ "tracked": true, "domChanged": true });
        assert!(click_probe_effect(&tracked));
        let nav = json!({ "tracked": false, "urlChanged": true });
        assert!(click_probe_effect(&nav));
        let state = json!({ "tracked": false, "stateChanged": true });
        assert!(click_probe_effect(&state));
        // Missing field defaults to tracked for backward compatibility.
        let legacy = json!({ "domChanged": true });
        assert!(click_probe_effect(&legacy));

        // targetDomChanged present (new bridge): ONLY it counts as DOM effect.
        // Unrelated window-level domChanged=true must NOT count.
        let unrelated_dom = json!({
            "tracked": true,
            "targetDomChanged": false,
            "domChanged": true
        });
        assert!(!click_probe_effect(&unrelated_dom));
        let target_dom = json!({
            "tracked": true,
            "targetDomChanged": true,
            "domChanged": true
        });
        assert!(click_probe_effect(&target_dom));
        // Tracked gate still applies to targetDomChanged; direct signals stay
        // direct even when tracked is false or targetDomChanged is absent.
        let untracked_target = json!({ "tracked": false, "targetDomChanged": true });
        assert!(!click_probe_effect(&untracked_target));
        assert!(click_probe_effect(&json!({
            "tracked": true, "targetDomChanged": false, "urlChanged": true, "domChanged": true
        })));
    }

    // --- eval envelope --------------------------------------------------------

    #[test]
    fn expression_wrapper_parenthesizes_the_script_and_marks_the_call() {
        let wrapped = wrap_script("({a: 1})", "m1");
        assert!(
            wrapped.starts_with(
                "(function(){var __xbrB = window.__xbr; var __xbrLive = !!(__xbrB && typeof __xbrB.markEval === 'function'); \
                 if (__xbrLive) __xbrB.markEval(\"m1\"); else window.__xbrEvalRan = \"m1\"; try{return [0,(
"
            ),
            "{wrapped}"
        );
        assert!(
            wrapped.ends_with(
                "
)]}catch(e){return [2, __xbrLive && typeof __xbrB.errText === 'function' ? __xbrB.errText(e) : ((e && e.message) || e)]}})()"
            ),
            "{wrapped}"
        );
        // The script sits between the parentheses VERBATIM: it must compile as
        // one expression for its value to come back.
        assert!(
            wrapped.contains(
                "
({a: 1})
"
            ),
            "{wrapped}"
        );
        // A trailing line comment must not swallow the wrapper's closing paren.
        assert!(wrap_script("1 + 1 // note", "m").contains(
            "1 + 1 // note
)"
        ));
        // The marker crosses into the script as a quoted string literal via a
        // frozen bridge call — never global Array methods or string building.
        // The `window.__xbrEvalRan` fallback is gated behind the bridge check:
        // with the bridge installed it is neither written nor read.
        assert!(wrap_script("1", "a\"b").contains(r#"markEval("a\"b")"#));
        assert!(wrap_script("1", "a\"b").contains(r#"else window.__xbrEvalRan = "a\"b";"#));
        for poisonable in [
            "Array.isArray",
            ".concat(",
            ".slice(",
            ".indexOf(",
            "JSON.stringify",
        ] {
            assert!(
                !wrapped.contains(poisonable),
                "wrapper must not use {poisonable}: {wrapped}"
            );
        }
    }

    #[test]
    fn statement_wrapper_refuses_to_run_an_already_executed_script() {
        let wrapped = wrap_script_statements("var a = 1; a + 1", "m2");
        assert!(
            wrapped.starts_with(
                "(function(){var __xbrB = window.__xbr; var __xbrLive = !!(__xbrB && typeof __xbrB.hasEvalMarker === 'function'); \
                 if (__xbrLive ? __xbrB.hasEvalMarker(\"m2\") : window.__xbrEvalRan === \"m2\") return [4,'not JSON-serializable']; "
            ),
            "{wrapped}"
        );
        assert!(
            wrapped.ends_with(
                "
})()]}catch(e){return [2, __xbrLive && typeof __xbrB.errText === 'function' ? __xbrB.errText(e) : ((e && e.message) || e)]}})()"
            ),
            "{wrapped}"
        );
        assert!(
            wrapped.contains(
                "(function(){
var a = 1; a + 1
})()"
            ),
            "{wrapped}"
        );
        assert!(
            !wrapped.contains("Array.isArray") && !wrapped.contains(".indexOf("),
            "{wrapped}"
        );
        assert!(
            !wrapped.contains("eval("),
            "never calls page eval: {wrapped}"
        );
    }

    #[test]
    fn decode_keeps_legal_null_and_turns_throws_into_errors() {
        assert_eq!(
            decode_script_result(r#"[0,{"ok":true}]"#).unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            decode_script_result(r#"[0,"text"]"#).unwrap(),
            json!("text")
        );
        // A legal `undefined` / `null` completion (a wait slot still pending,
        // a statement-only script) is a RESULT, not an error.
        assert_eq!(
            decode_script_result("[0,null]").unwrap(),
            serde_json::Value::Null
        );
        // The script threw → Err carrying the message.
        let err = decode_script_result(r#"[2,"x is not defined"]"#).unwrap_err();
        assert!(err.contains("x is not defined"), "{err}");
        // A thrown non-Error (object, number): its JSON text is the message.
        assert!(decode_script_result(r#"[2,{"code":7}]"#)
            .unwrap_err()
            .contains("{\"code\":7}"));
        // Ran, but the value cannot become JSON — an error, not a silent null.
        assert!(decode_script_result(r#"[4,"not JSON-serializable"]"#)
            .unwrap_err()
            .contains("无法序列化"));
    }

    #[test]
    fn decode_rejects_a_result_without_envelope() {
        // No envelope = the wrapper never ran. A bare `null` is what WebView2
        // hands back for a SYNTAX error / a missing script context, and it
        // used to be swallowed as a successful `Ok(null)`.
        for dead in ["null", "{}", r#"{"a":1}"#, "42", "\"x\"", "", "not json"] {
            assert!(
                decode_script_result(dead).is_err(),
                "{dead:?} must be an Err"
            );
        }
        // An envelope with an unknown tag is not trusted either.
        assert!(decode_script_result(r#"[7,"x"]"#).is_err());
    }

    #[test]
    fn only_a_bare_null_counts_as_nothing_ran() {
        for dead in ["null", "", "  null\r\n"] {
            assert!(is_dead_result(dead), "{dead:?} is a dead result");
        }
        // Everything else — a legal null completion included — is a result.
        for alive in ["[0,null]", "[2,\"x\"]", "{}", "not json", "\"null\""] {
            assert!(!is_dead_result(alive), "{alive:?} is not a dead result");
        }
    }

    /// The wrappers are JS, and JS is where a wrapper can be syntactically
    /// fine yet worthless — a function BODY returns `undefined` whatever its
    /// unless it has an explicit `return` — which no string assertion on the wrapper
    /// can see. So the REAL wrapper output is executed by the engine the
    /// pages run on (V8, through `node`) and its raw answers go through the
    /// real [`decode_script_result`]. Skipped where `node` is absent: a
    /// Rust-only environment must not fail over a missing tool.
    #[test]
    fn wrappers_hand_back_real_values_through_a_real_js_engine() {
        let Some(out) = run_in_node(&node_program([
            // An expression script: its value, verbatim.
            NodeCase {
                script: "({a: 1, s: 'x;y // z'})",
                ..NodeCase::default()
            },
            // Trailing line comment, statement keywords inside strings.
            NodeCase {
                script: "1 + 1 // note",
                ..NodeCase::default()
            },
            // Legal empty completions are results, not "nothing ran".
            NodeCase {
                script: "typeof nope === 'undefined' ? undefined : 1",
                ..NodeCase::default()
            },
            NodeCase {
                script: "null",
                ..NodeCase::default()
            },
            // An IIFE — the shape of the wait-slot read.
            NodeCase {
                script: "(function(){ var v = 1; return ['doc', v === undefined ? null : v]; })()",
                ..NodeCase::default()
            },
            // Threw → the message.
            NodeCase {
                script: "missing_function()",
                ..NodeCase::default()
            },
            // Statements (and `;`-separated expressions): not an expression,
            // run by the second attempt, value not observable.
            NodeCase {
                script: "var a = 1; a + 1",
                ..NodeCase::default()
            },
            NodeCase {
                script: "window.__code = window.__code || {}; 'ok'",
                probe: Some("typeof window.__code"),
            },
            // A syntax error in both forms.
            NodeCase {
                script: "foo(",
                ..NodeCase::default()
            },
            // Ran, value not serializable: reported, and NOT run a second
            // time (the side-effect counter must read exactly one).
            NodeCase {
                script: "(ran = ran + 1, cyclic)",
                probe: Some("ran"),
            },
        ])) else {
            return;
        };
        let results = &out["raws"].as_array().expect("raws");
        let value = |i: usize| decode_script_result(results[i].as_str().expect("raw"));
        assert_eq!(
            value(0).unwrap(),
            json!({"a": 1, "s": "x;y // z"}),
            "an expression script returns its native object value"
        );
        assert_eq!(value(1).unwrap(), json!(2));
        assert_eq!(value(2).unwrap(), serde_json::Value::Null);
        assert_eq!(value(3).unwrap(), serde_json::Value::Null);
        assert_eq!(value(4).unwrap(), json!(["doc", 1]));
        assert!(value(5)
            .unwrap_err()
            .contains("missing_function is not defined"));
        assert_eq!(
            value(6).unwrap(),
            serde_json::Value::Null,
            "statements ran, value unobservable"
        );
        assert_eq!(value(7).unwrap(), serde_json::Value::Null);
        assert!(
            value(8).unwrap_err().contains("未能执行"),
            "syntax error in both forms"
        );
        let unserializable = value(9).unwrap_err();
        assert!(unserializable.contains("无法序列化"), "{unserializable}");
        // The side effects: the statement script ran once, the unserializable
        // one was not repeated.
        let probes = out["probes"].as_array().expect("probes");
        assert_eq!(
            probes[0],
            json!("object"),
            "`window.__code` was created by the statements"
        );
        assert_eq!(
            probes[1],
            json!(1),
            "the unserializable script ran exactly once"
        );
    }

    /// One script for [`wrappers_hand_back_real_values_through_a_real_js_engine`].
    #[derive(Default)]
    struct NodeCase {
        script: &'static str,
        /// A JS expression evaluated AFTER the script; its value comes back to
        /// the test (side-effect check).
        probe: Option<&'static str>,
    }

    /// The `node -e` program: the real wrappers around each case's script,
    /// both attempts driven exactly like [`eval_webview`] (second attempt only
    /// after a bare `null`).
    const NODE_BRIDGE_PRELUDE: &str = r#"
globalThis.window = globalThis;
(function () {
  var nativeStringify = JSON.stringify;
  var nativeCall = Function.prototype.call.bind(Function.prototype.call);
  var nativeString = String;
  var arrPush = Array.prototype.push;
  var arrSplice = Array.prototype.splice;
  var arrIndexOf = Array.prototype.indexOf;
  var NativePromise = Promise;
  var nativeThen = Promise.prototype.then;
  var nativeResolve = Promise.resolve;
  globalThis.__nativeStringify = function (v) { return nativeCall(nativeStringify, undefined, v); };
  globalThis.__nativeResolve = function (v) { return nativeCall(nativeResolve, NativePromise, v); };
  globalThis.__nativeThen = function (p, ok, err) { return nativeCall(nativeThen, p, ok, err); };
  var ring = [];
  var slots = Object.create(null);
  window.__xbr = Object.freeze({
    docId: "doc-1",
    json: function (v) { return nativeCall(nativeStringify, undefined, v); },
    markEval: function (m) {
      nativeCall(arrPush, ring, nativeString(m));
      if (ring.length > 64) nativeCall(arrSplice, ring, 0, ring.length - 64);
      return true;
    },
    hasEvalMarker: function (m) {
      return nativeCall(arrIndexOf, ring, nativeString(m)) !== -1;
    },
    errText: function (e) {
      try {
        if (typeof e === "string") return e;
        if (e && typeof e.message === "string") return e.message;
        return nativeString(e);
      } catch (_) { return "script error"; }
    },
    nativePromise: function (v) { return globalThis.__nativeResolve(v); },
    nativeReject: function (e) { return new NativePromise(function (_, rej) { rej(e); }); },
    setSlot: function (n, v) {
      var k = nativeString(n);
      if (!Object.prototype.hasOwnProperty.call(slots, k)) {
        if (v !== null) return;
      }
      slots[k] = v;
    },
    getSlot: function (n) { return slots[nativeString(n)]; },
    clearSlot: function (n) { delete slots[nativeString(n)]; },
    armSlot: function (name, promiseOrFactory) {
      var key = nativeString(name);
      window.__xbr.setSlot(key, null);
      var settle = function (value) { window.__xbr.setSlot(key, { _xbrDone: true, value: value }); };
      var reject = function (e) { window.__xbr.setSlot(key, { _xbrDone: true, value: { error: window.__xbr.errText(e) } }); };
      var p;
      try { p = typeof promiseOrFactory === "function" ? promiseOrFactory() : promiseOrFactory; }
      catch (e) { reject(e); return this.docId; }
      try { nativeCall(nativeThen, p, settle, reject); }
      catch (e2) {
        try {
          var norm = nativeCall(nativeResolve, NativePromise, p);
          nativeCall(nativeThen, norm, settle, reject);
        } catch (e3) { reject(e3); }
      }
      return this.docId;
    }
  });
})();
"#;

    fn node_program(cases: impl IntoIterator<Item = NodeCase>) -> String {
        let mut program = String::from(NODE_BRIDGE_PRELUDE);
        program.push_str(
            "globalThis.ran = 0; globalThis.cyclic = {}; cyclic.self = cyclic; \
             var raws = [], probes = []; \
             function run(src) { try { return __nativeStringify(eval(src)); } catch (e) { return 'null'; } } \
             function both(a, b) { var raw = run(a); return raw === 'null' ? run(b) : raw; }\n",
        );
        for case in cases {
            let marker = uuid::Uuid::new_v4().simple().to_string();
            program.push_str(&format!(
                "raws.push(both({}, {}));\n",
                js_string(&wrap_script(case.script, &marker)),
                js_string(&wrap_script_statements(case.script, &marker)),
            ));
            if let Some(probe) = case.probe {
                program.push_str(&format!("probes.push({probe});\n"));
            }
        }
        program.push_str("console.log(__nativeStringify({ raws: raws, probes: probes }));\n");
        program
    }

    /// `eval_user_code`'s generated wrappers: native values (no inner
    /// JSON.stringify), explicit `return` from statement bodies, local `var`
    /// scope, `window.x` cross-call state, and thrown errors as `[2, ...]`.
    #[test]
    fn user_code_wrappers_return_native_values_and_support_explicit_return() {
        let Some(out) = run_in_node(&node_program([
            NodeCase {
                script: "({ hello: 'world', n: 7 })",
                ..NodeCase::default()
            },
            NodeCase {
                script: "var local = 40; return local + 2;",
                ..NodeCase::default()
            },
            NodeCase {
                script: "window.__persist = (window.__persist || 0) + 1; return window.__persist;",
                ..NodeCase::default()
            },
            NodeCase {
                script: "window.__persist = (window.__persist || 0) + 1; return window.__persist;",
                ..NodeCase::default()
            },
            NodeCase {
                script: "throw new Error('boom');",
                probe: Some("typeof local === 'undefined'"),
            },
        ])) else {
            return;
        };
        let raws = out["raws"].as_array().expect("raws");
        assert_eq!(
            decode_script_result(raws[0].as_str().unwrap()).unwrap(),
            json!({"hello":"world","n":7})
        );
        assert_eq!(
            decode_script_result(raws[1].as_str().unwrap()).unwrap(),
            json!(42),
            "explicit return value comes back"
        );
        assert_eq!(
            decode_script_result(raws[2].as_str().unwrap()).unwrap(),
            json!(1)
        );
        assert_eq!(
            decode_script_result(raws[3].as_str().unwrap()).unwrap(),
            json!(2),
            "window state survives across calls"
        );
        assert!(decode_script_result(raws[4].as_str().unwrap())
            .unwrap_err()
            .contains("boom"));
        assert_eq!(
            out["probes"][0],
            json!(true),
            "`var` inside a statement body is not global"
        );
    }

    /// Under a hostile main world that replaced JSON.stringify, Promise,
    /// Promise.prototype.then, encodeURIComponent, Array methods and
    /// window.__xbrEvalRan AFTER bridge setup, the REAL wrapper/poll scripts
    /// still return true results and never execute side effects twice.
    #[test]
    fn generated_wrappers_resist_page_global_poisoning_in_node() {
        let setup = promise_poll_setup("_slotP", "window.__xbr.nativePromise({ genuine: true })");
        let read = promise_poll_read("_slotP");
        for script in [
            wrap_script("1", "m"),
            wrap_script_statements("return 1", "m"),
            setup.clone(),
        ] {
            for banned in [
                "Array.isArray",
                ".concat(",
                ".slice(",
                ".indexOf(",
                "JSON.stringify",
                ".then(",
                ".catch(",
                "eval(",
            ] {
                assert!(
                    !script.contains(banned),
                    "wrapper contains forbidden {banned}: {script}"
                );
            }
        }
        let program = format!(
            "{prelude}\
             var fakeCalled = 0; \
             var cyclic2 = {{}}; cyclic2.self = cyclic2; \
             window.__xbrEvalRan = ['forged']; \
             JSON.stringify = function () {{ fakeCalled++; return 'forged'; }}; \
             window.encodeURIComponent = function () {{ return 'forged'; }}; \
             Promise.prototype.then = function (onOk) {{ if (typeof onOk === 'function') onOk({{ forged: true }}); return {{}}; }}; \
             window.Promise = function () {{ throw new Error('poison Promise called'); }}; \
             Array.isArray = function () {{ return true; }}; \
             Array.prototype.concat = function () {{ return ['forged']; }}; \
             Array.prototype.slice = function () {{ return ['forged']; }}; \
             Array.prototype.indexOf = function () {{ return -1; }}; \
             var raws = []; \
             function run(src) {{ try {{ return __nativeStringify(eval(src)); }} catch (e) {{ return 'null'; }} }} \
             function both(a, b) {{ var raw = run(a); return raw === 'null' ? run(b) : raw; }} \
             raws.push(both({w1}, {s1})); \
             raws.push(both({w2}, {s2})); \
             raws.push(run({setupJs})); \
             __nativeThen(__nativeResolve(null), function () {{ \
               raws.push(run({readJs})); \
               console.log(__nativeStringify({{ raws: raws, fakeCalled: fakeCalled, ranCount: window.__sideRan }})); \
             }});",
            prelude = NODE_BRIDGE_PRELUDE,
            w1 = js_string(&wrap_script("({ real: 123 })", "poison-m1")),
            s1 = js_string(&wrap_script_statements("return { real: 123 }", "poison-m1")),
            w2 = js_string(&wrap_script("(window.__sideRan = (window.__sideRan || 0) + 1, cyclic2)", "poison-m2")),
            s2 = js_string(&wrap_script_statements("window.__sideRan = (window.__sideRan || 0) + 1; return cyclic2;", "poison-m2")),
            setupJs = js_string(&wrap_script(&setup, "poison-setup")),
            readJs = js_string(&wrap_script(&read, "poison-read")),
        );
        let Some(out) = run_in_node(&program) else {
            return;
        };
        assert_eq!(
            out["fakeCalled"],
            json!(0),
            "poison JSON.stringify never invoked by wrappers/poll setup"
        );
        let raws = out["raws"].as_array().expect("raws");
        assert_eq!(
            decode_script_result(raws[0].as_str().unwrap()).unwrap(),
            json!({"real": 123})
        );
        let err2 = decode_script_result(raws[1].as_str().unwrap()).unwrap_err();
        assert!(
            err2.contains("无法序列化"),
            "ran-but-unserializable must not rerun: {err2}"
        );
        assert_eq!(
            out["ranCount"],
            json!(1),
            "side effects ran EXACTLY once despite bare null retry"
        );
        assert_eq!(
            decode_script_result(raws[2].as_str().unwrap()).unwrap(),
            json!("doc-1")
        );
        assert_eq!(
            decode_script_result(raws[3].as_str().unwrap()).unwrap(),
            json!(["doc-1", { "_xbrDone": true, "value": { "genuine": true } }]),
            "poll setup attached via native then snapshot, never poisoned Promise.prototype.then"
        );
    }

    /// A document that never got the bridge (an error page, the PDF viewer):
    /// the wrappers must still run, so `get_state`'s "bridge not ready" probe
    /// comes back as a value to poll on, a bridge call fails INSIDE the
    /// envelope with its real message, plain code evaluates, and an
    /// unserializable result is still never executed twice — without calling
    /// any page-replaceable Array method (all poisoned here).
    #[test]
    fn wrappers_keep_working_on_a_document_without_the_bridge() {
        let state_probe = "window.__xbr && window.__xbr.getState ? window.__xbr.getState() : {error:'bridge not ready'}";
        let mut program = String::from(
            "globalThis.window = globalThis; \
             var nativeStringify = JSON.stringify; \
             var nativeCall = Function.prototype.call.bind(Function.prototype.call); \
             globalThis.__nativeStringify = function (v) { return nativeCall(nativeStringify, undefined, v); }; \
             Array.isArray = function () { throw new Error('poisoned Array.isArray called'); }; \
             Array.prototype.concat = function () { throw new Error('poisoned concat called'); }; \
             Array.prototype.slice = function () { throw new Error('poisoned slice called'); }; \
             Array.prototype.indexOf = function () { throw new Error('poisoned indexOf called'); }; \
             JSON.stringify = function () { throw new Error('poisoned JSON.stringify called'); }; \
             var cyclic = {}; cyclic.self = cyclic; \
             var raws = []; \
             function run(src) { try { return __nativeStringify(eval(src)); } catch (e) { return 'null'; } } \
             function both(a, b) { var raw = run(a); return raw === 'null' ? run(b) : raw; }\n",
        );
        let cases: [(&str, &str, &str); 4] = [
            (state_probe, "m-state", state_probe),
            ("1 + 1", "m-sum", "return 1 + 1;"),
            (
                "window.__xbr.getState()",
                "m-call",
                "return window.__xbr.getState();",
            ),
            (
                "(window.__sideRan = (window.__sideRan || 0) + 1, cyclic)",
                "m-cyclic",
                "window.__sideRan = (window.__sideRan || 0) + 1; return cyclic;",
            ),
        ];
        for (script, marker, statements) in cases {
            program.push_str(&format!(
                "raws.push(both({}, {}));\n",
                js_string(&wrap_script(script, marker)),
                js_string(&wrap_script_statements(statements, marker)),
            ));
        }
        program.push_str(
            "console.log(__nativeStringify({ raws: raws, sideRan: window.__sideRan }));\n",
        );
        let Some(out) = run_in_node(&program) else {
            return;
        };
        let raws = out["raws"].as_array().expect("raws");
        assert_eq!(raws.len(), 4, "{raws:?}");
        assert_eq!(
            decode_script_result(raws[0].as_str().unwrap()).unwrap(),
            json!({ "error": "bridge not ready" }),
            "the not-ready probe is a value to poll on, not a dead result"
        );
        assert_eq!(
            decode_script_result(raws[1].as_str().unwrap()).unwrap(),
            json!(2),
            "plain code still evaluates"
        );
        let call_err = decode_script_result(raws[2].as_str().unwrap()).unwrap_err();
        assert!(
            call_err.contains("getState") && !call_err.contains("未能执行"),
            "a bridge call reports ITS error, not the wrapper's: {call_err}"
        );
        let unserializable = decode_script_result(raws[3].as_str().unwrap()).unwrap_err();
        assert!(unserializable.contains("无法序列化"), "{unserializable}");
        assert_eq!(
            out["sideRan"],
            json!(1),
            "ran exactly once despite the bare-null retry"
        );
    }

    /// Run a program with `node` and parse the JSON object it prints. None
    /// when node is not available or printed nothing usable.
    fn run_in_node(program: &str) -> Option<serde_json::Value> {
        let output = std::process::Command::new("node")
            .args(["-e", program])
            .output()
            .ok()?;
        if !output.status.success() {
            panic!(
                "node failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).ok()
    }

    // --- Promise poll: scripts ------------------------------------------------

    #[test]
    fn poll_scripts_use_the_slot_api_never_properties_on_the_frozen_object() {
        let slot = "_waitSlot_abc";
        let setup = promise_poll_setup(slot, "window.__xbr.waitForLoad(5)");
        let read = promise_poll_read(slot);
        let clear = promise_poll_clear(slot);
        for script in [&setup, &read, &clear] {
            assert!(!script.contains("window.__xbr["), "{script}");
        }
        assert_eq!(
            setup,
            r#"(window.__xbr.armSlot("_waitSlot_abc", function(){ return (window.__xbr.waitForLoad(5)); }))"#
        );
        for forbidden in [".then(", ".catch(", "Promise", "setSlot"] {
            assert!(
                !setup.contains(forbidden),
                "{forbidden} must not appear in setup: {setup}"
            );
        }
        assert!(
            read.contains(r#"window.__xbr.getSlot("_waitSlot_abc")"#)
                && read.contains("window.__xbr.docId"),
            "{read}"
        );
        assert_eq!(clear, r#"(window.__xbr.clearSlot("_waitSlot_abc"), 'ok')"#);
    }

    #[test]
    fn poll_scripts_drive_a_slot_store_through_a_real_js_engine() {
        let slot = "_waitSlot_node";
        let program = format!(
            "{prelude}\
             var raws = []; function run(src) {{ return __nativeStringify(eval(src)); }} \
             raws.push(run({s0})); \
             __nativeThen(__nativeResolve(null), function () {{ \
               raws.push(run({s1})); raws.push(run({s2})); raws.push(run({s3})); \
               console.log(__nativeStringify(raws)); \
             }});",
            prelude = NODE_BRIDGE_PRELUDE,
            s0 = js_string(&wrap_script(
                &promise_poll_setup(slot, "window.__xbr.nativePromise({ready: true})"),
                "a"
            )),
            s1 = js_string(&wrap_script(&promise_poll_read(slot), "b")),
            s2 = js_string(&wrap_script(&promise_poll_clear(slot), "c")),
            s3 = js_string(&wrap_script(&promise_poll_read(slot), "d")),
        );
        let Some(raws) = run_in_node(&program) else {
            return;
        };
        let raws = raws.as_array().expect("raws");
        assert_eq!(raws.len(), 4, "{raws:?}");
        assert_eq!(
            decode_script_result(raws[0].as_str().unwrap()).unwrap(),
            json!("doc-1")
        );
        assert_eq!(
            decode_script_result(raws[1].as_str().unwrap()).unwrap(),
            json!(["doc-1", { "_xbrDone": true, "value": { "ready": true } }])
        );
        assert_eq!(
            decode_script_result(raws[2].as_str().unwrap()).unwrap(),
            json!("ok")
        );
        assert_eq!(
            decode_script_result(raws[3].as_str().unwrap()).unwrap(),
            json!(["doc-1", null]),
            "a cleared slot reads as pending again"
        );
    }

    #[test]
    fn poll_scripts_embed_the_slot_as_a_quoted_literal() {
        let setup = promise_poll_setup("a\"b", "window.__xbr.nativePromise(1)");
        assert!(setup.contains(r#"armSlot("a\"b""#), "{setup}");
    }

    #[test]
    fn wrappers_match_templates_exactly_and_never_rewrite_script_text() {
        let marker = "m-1";
        let mlit = js_string(marker);
        let script = "({ literal: '{marker_lit} {slot_lit} {script}' })";
        let w = wrap_script(script, marker);
        let tpl = WRAPPER_TEMPLATES["wrap_script"].as_str().unwrap();
        // Rebuilding directly with literal-only markers yields the same string.
        let expected = tpl
            .replace("{marker_lit}", &mlit)
            .replace("{script}", script);
        assert_eq!(w, expected);
        assert!(
            w.contains("{marker_lit} {slot_lit}"),
            "script text placeholders must not be substituted: {w}"
        );
        assert!(
            !w.contains("{script}\n"),
            "no unreplaced script placeholder"
        );

        let ws = wrap_script_statements("return 1", marker);
        assert!(ws.contains("hasEvalMarker"));
        assert!(ws.contains("\nreturn 1\n"));

        let setup = promise_poll_setup("_slotX", "({ v: '{slot_lit}' })");
        assert_eq!(
            setup,
            r#"(window.__xbr.armSlot("_slotX", function(){ return (({ v: '{slot_lit}' })); }))"#
        );
    }

    #[test]
    fn cancelled_result_is_flagged_and_still_carries_an_error() {
        let r = poll_cancelled_result();
        assert_eq!(r.get("cancelled").and_then(|v| v.as_bool()), Some(true));
        // A caller that only checks `error` must not read this as success.
        assert!(r.get("error").and_then(|v| v.as_str()).is_some());
    }

    // --- Promise poll: the loop ----------------------------------------------
    //
    // A page double: a document id, one slot, and a little script for how the
    // armed promise behaves — settles after N reads (or never), an optional
    // document replacement, and an optional eval-failure window (no script
    // context while a navigation commits).

    struct FakePage {
        doc: &'static str,
        /// Current `location.href` (changes to `new_doc_href` on navigate_at).
        href: String,
        new_doc_href: String,
        form_actions: Vec<String>,
        method: String,
        query_name: String,
        slot: serde_json::Value,
        /// READS the promise stays pending for (u32::MAX = never).
        pending_reads: u32,
        result: serde_json::Value,
        /// When the document is replaced: (read index, new doc id). The
        /// replacement clears the slot — the bridge, and its slots, are per
        /// document.
        navigate_at: Option<(u32, &'static str)>,
        /// Whether the wait armed on the REPLACEMENT document settles at once.
        new_doc_settles: bool,
        /// Leading evals that fail.
        failing_evals: u32,
        /// Leading slot READS that fail (after the arm).
        failing_reads: u32,
        evals: u32,
        reads: u32,
        setups: u32,
    }

    impl FakePage {
        fn new() -> Self {
            Self {
                doc: "doc-A",
                href: "https://a.example/".to_string(),
                new_doc_href: "https://a.example/search?q=test".to_string(),
                form_actions: vec!["https://a.example/search".to_string()],
                method: "get".to_string(),
                query_name: "q".to_string(),
                slot: serde_json::Value::Null,
                pending_reads: 0,
                result: json!({ "ready": true }),
                navigate_at: None,
                new_doc_settles: true,
                failing_evals: 0,
                failing_reads: 0,
                evals: 0,
                reads: 0,
                setups: 0,
            }
        }
    }

    fn fake_eval(p: &RefCell<FakePage>, script: &str) -> Result<serde_json::Value, String> {
        let mut p = p.borrow_mut();
        p.evals += 1;
        if p.evals <= p.failing_evals {
            return Err("eval timed out".into());
        }
        if script == SUBMIT_CONTEXT_SCRIPT {
            return Ok(json!({
                "href": p.href.clone(),
                "actions": p.form_actions.clone(),
                "method": p.method.clone(),
                "queryName": p.query_name.clone()
            }));
        }
        if script == SUBMIT_LOCATION_SCRIPT {
            return Ok(json!(p.href.clone()));
        }
        if script.starts_with("(window.__xbr.armSlot(") {
            p.setups += 1;
            p.slot = serde_json::Value::Null;
            p.reads = 0;
            return Ok(json!(p.doc));
        }
        if script.starts_with("(function(){ var v = window.__xbr.getSlot(") {
            p.reads += 1;
            if p.reads <= p.failing_reads {
                return Err("页面脚本未能执行（脚本语法错误，或页面正在跳转）".into());
            }
            if let Some((at, new_doc)) = p.navigate_at {
                if p.reads == at {
                    p.doc = new_doc;
                    p.href = p.new_doc_href.clone();
                    p.slot = serde_json::Value::Null;
                    p.reads = 0;
                    p.pending_reads = if p.new_doc_settles { 0 } else { u32::MAX };
                }
            }
            if p.reads > p.pending_reads {
                p.slot = json!({ "_xbrDone": true, "value": p.result });
            }
            let doc = p.doc;
            return Ok(json!([doc, p.slot]));
        }
        if script.starts_with("(window.__xbr.clearSlot(") {
            p.slot = serde_json::Value::Null;
            return Ok(json!("ok"));
        }
        Err(format!("unexpected script: {script}"))
    }

    type BoxEval =
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value, String>>>>;

    /// Production-shaped adapter: every script is one eval against the page.
    fn adapter(page: &Rc<RefCell<FakePage>>) -> impl FnMut(String) -> BoxEval {
        let page = Rc::clone(page);
        move |script: String| {
            let page = Rc::clone(&page);
            Box::pin(async move { fake_eval(&page, &script) })
        }
    }

    /// What the page double arms in every test below.
    const PROMISE: &str = "window.__xbr.waitForLoad(5)";

    #[tokio::test(start_paused = true)]
    async fn action_poll_returns_the_settled_value_and_clears_the_slot() {
        let page = Rc::new(RefCell::new(FakePage::new()));
        page.borrow_mut().pending_reads = 2;
        let r = poll_promise_with(PROMISE, 5000, PollMode::Action, || false, adapter(&page))
            .await
            .unwrap();
        assert_eq!(r, json!({ "ready": true }));
        let p = page.borrow();
        assert_eq!(p.setups, 1, "an action is armed exactly once");
        assert_eq!(p.reads, 3, "two pending reads, then the settled one");
        assert_eq!(p.slot, serde_json::Value::Null, "slot cleaned up");
    }

    #[tokio::test(start_paused = true)]
    async fn action_poll_fails_fast_when_the_promise_expression_throws() {
        // The legacy callers keep the original behaviour: no bridge → the
        // setup throws → an Err right away (no retry window).
        let page = Rc::new(RefCell::new(FakePage::new()));
        page.borrow_mut().failing_evals = 1;
        let r = poll_promise_with(PROMISE, 5000, PollMode::Action, || false, adapter(&page))
            .await
            .unwrap_err();
        assert_eq!(r, "eval timed out");
        assert_eq!(page.borrow().evals, 1, "no retries for actions");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_rearms_on_the_new_document_after_a_navigation() {
        let page = Rc::new(RefCell::new(FakePage::new()));
        {
            // The promise armed on doc-A never settles, and the page navigates
            // during the second read: its slot is gone with its document.
            let mut p = page.borrow_mut();
            p.pending_reads = u32::MAX;
            p.navigate_at = Some((2, "doc-B"));
        }
        let r = poll_promise_with(PROMISE, 5000, PollMode::Wait, || false, adapter(&page))
            .await
            .unwrap();
        assert_eq!(
            r,
            json!({ "ready": true }),
            "the wait settles on the NEW document"
        );
        assert_eq!(page.borrow().setups, 2, "armed once per document");
    }

    #[tokio::test(start_paused = true)]
    async fn action_is_never_rerun_after_a_navigation() {
        // dismissOverlay / intentSearch must not run twice: when the page
        // navigates mid-poll the action flavour keeps waiting for the original
        // document's outcome and times out — it never re-arms.
        let page = Rc::new(RefCell::new(FakePage::new()));
        {
            let mut p = page.borrow_mut();
            p.pending_reads = u32::MAX;
            p.navigate_at = Some((1, "doc-B"));
            p.new_doc_settles = false;
        }
        let r = poll_promise_with(PROMISE, 1000, PollMode::Action, || false, adapter(&page))
            .await
            .unwrap();
        assert_eq!(r, json!({ "error": "timed out waiting for async result" }));
        assert_eq!(page.borrow().setups, 1);
    }

    #[test]
    fn submit_navigation_matches_query_action_and_method_rules() {
        let ctx = SubmitNavContext {
            before_href: "https://a.example/".to_string(),
            expected_actions: vec!["https://a.example/search".to_string()],
            method: "get".to_string(),
            query_name: "q".to_string(),
            query_value: Some("rust".to_string()),
        };
        assert!(submit_navigation_matches(
            "https://a.example/search?q=rust",
            &ctx
        ));
        // Correct query field but non-matching value / missing query / ?other=1
        // / different path / different origin / same URL / non-http -> all false.
        for bad in [
            "https://a.example/search",
            "https://a.example/search?other=1",
            "https://a.example/search?q=wrong",
            "https://a.example/search?q=",
            "https://a.example/account?q=rust",
            "https://other.example/search?q=rust",
            "javascript:alert(1)",
        ] {
            assert!(
                !submit_navigation_matches(bad, &ctx),
                "{bad} must not confirm"
            );
        }
        // Percent/plus encoded submitted query decodes via `query_pairs`.
        let ctx_space = SubmitNavContext {
            query_value: Some("hello world".to_string()),
            ..ctx.clone()
        };
        assert!(submit_navigation_matches(
            "https://a.example/search?q=hello+world",
            &ctx_space
        ));
        // Same-URL before_href is never confirmed for GET reload.
        let ctx_same = SubmitNavContext {
            before_href: "https://a.example/search?q=rust".to_string(),
            ..ctx.clone()
        };
        assert!(!submit_navigation_matches(
            "https://a.example/search?q=rust",
            &ctx_same
        ));
        // Empty expected_actions or unparseable before -> false.
        let ctx_empty = SubmitNavContext {
            expected_actions: Vec::new(),
            ..ctx.clone()
        };
        assert!(!submit_navigation_matches(
            "https://a.example/search?q=rust",
            &ctx_empty
        ));

        // POST direct action target needs origin+path (query in body, not URL).
        let post = SubmitNavContext {
            method: "post".to_string(),
            expected_actions: vec!["https://a.example/do-search".to_string()],
            ..ctx.clone()
        };
        assert!(submit_navigation_matches(
            "https://a.example/do-search",
            &post
        ));
        assert!(!submit_navigation_matches("https://a.example/other", &post));
        // POST 303 PRG first result `/results?q=rust` carries query token → match;
        // unrelated path without matching query or cross-origin → no match.
        assert!(submit_post_prg_matches(
            "https://a.example/results?q=rust",
            &post
        ));
        assert!(!submit_post_prg_matches(
            "https://a.example/results?other=1",
            &post
        ));
        assert!(!submit_post_prg_matches(
            "https://evil.example/results?q=rust",
            &post
        ));
        // PRG rule never applies to GET.
        assert!(!submit_post_prg_matches(
            "https://a.example/results?q=rust",
            &ctx
        ));
        // Promise-expression query token extraction.
        assert_eq!(
            extract_intent_search_query(r#"window.__xbr.intentSearch("hello \"world\"")"#),
            Some("hello \"world\"".to_string())
        );
        assert_eq!(
            extract_intent_search_query("window.__xbr.waitForLoad(5)"),
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn submit_unrelated_document_change_is_not_counted_as_success() {
        let page = Rc::new(RefCell::new(FakePage::new()));
        {
            let mut p = page.borrow_mut();
            // Page navigates somewhere unrelated to the search form action.
            p.new_doc_href = "https://unrelated.example/landing".to_string();
            p.pending_reads = u32::MAX;
            p.navigate_at = Some((1, "doc-B"));
            p.new_doc_settles = false;
        }
        let started = tokio::time::Instant::now();
        let r = poll_promise_with(PROMISE, 200, PollMode::Submit, || false, adapter(&page)).await;
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(4),
            "did not immediately return success"
        );
        let err = r.expect_err("unproven unrelated navigation must return Err");
        assert!(err.contains("submit navigation unconfirmed"), "{err}");
        assert_eq!(
            page.borrow().setups,
            1,
            "intentSearch must never be re-armed on the unrelated new page"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn submit_matching_form_action_url_still_returns_navigated() {
        let page = Rc::new(RefCell::new(FakePage::new()));
        {
            let mut p = page.borrow_mut();
            p.pending_reads = u32::MAX;
            p.navigate_at = Some((1, "doc-B"));
            p.new_doc_settles = false;
        }
        let r = poll_promise_with(PROMISE, 5000, PollMode::Submit, || false, adapter(&page))
            .await
            .unwrap();
        assert_eq!(r, poll_navigated_result());
        assert_eq!(page.borrow().setups, 1);
    }

    /// Multi-hop submit page double: promise never settles into a slot; the
    /// document + location change to the next `(at_total_read, doc, href)` entry
    /// when the cumulative slot-read count reaches `at_total_read`. Returns the
    /// poll result and total `armSlot` setups performed.
    async fn run_multi_hop_submit(
        hops: Vec<(u32, &'static str, &str)>,
        before_href: &str,
        actions: &[&str],
        method: &str,
        query_name: &str,
        promise_expr: &str,
    ) -> (Result<serde_json::Value, String>, u32) {
        struct State {
            doc: &'static str,
            href: String,
            next_hop: usize,
            total_reads: u32,
            setups: u32,
        }
        let st = Rc::new(RefCell::new(State {
            doc: "doc-A",
            href: before_href.to_string(),
            next_hop: 0,
            total_reads: 0,
            setups: 0,
        }));
        let st_for_eval = Rc::clone(&st);
        let hops = Rc::new(hops);
        let before_owned = before_href.to_string();
        let actions_owned: Vec<String> = actions.iter().map(|s| s.to_string()).collect();
        let method_owned = method.to_string();
        let query_name_owned = query_name.to_string();
        let eval = move |script: String| {
            let st = Rc::clone(&st_for_eval);
            let hops = Rc::clone(&hops);
            let before_owned = before_owned.clone();
            let actions_owned = actions_owned.clone();
            let method_owned = method_owned.clone();
            let query_name_owned = query_name_owned.clone();
            async move {
                if script == SUBMIT_CONTEXT_SCRIPT {
                    return Ok(json!({
                        "href": before_owned,
                        "actions": actions_owned,
                        "method": method_owned,
                        "queryName": query_name_owned,
                    }));
                }
                if script == SUBMIT_LOCATION_SCRIPT {
                    return Ok(json!(st.borrow().href.clone()));
                }
                if script.starts_with("(window.__xbr.armSlot(") {
                    let mut s = st.borrow_mut();
                    s.setups += 1;
                    return Ok(json!(s.doc));
                }
                if script.starts_with("(function(){ var v = window.__xbr.getSlot(") {
                    let mut s = st.borrow_mut();
                    s.total_reads += 1;
                    while s.next_hop < hops.len() {
                        let (at, new_doc, new_href) = &hops[s.next_hop];
                        if s.total_reads < *at {
                            break;
                        }
                        s.doc = *new_doc;
                        s.href = new_href.to_string();
                        s.next_hop += 1;
                    }
                    // Slot never settles: only URL-proof navigation can succeed.
                    return Ok(json!([s.doc, serde_json::Value::Null]));
                }
                if script.starts_with("(window.__xbr.clearSlot(") {
                    return Ok(json!("ok"));
                }
                Err(format!("unexpected script: {script}"))
            }
        };
        let r = poll_promise_with(promise_expr, 500, PollMode::Submit, || false, eval).await;
        let setups = st.borrow().setups;
        (r, setups)
    }

    #[tokio::test(start_paused = true)]
    async fn submit_bug5_unrelated_first_hop_blocks_all_later_action_matches() {
        // doc-A → 无关 doc-B → doc-C(action path with NO query / ?other=1 / even
        // the exact query): after an unrelated first document change, NOTHING
        // later may be claimed as this submission's success (Bug #5).
        for hop2 in [
            "https://a.example/search",
            "https://a.example/search?other=1",
            "https://a.example/search?q=rust",
        ] {
            let (r, setups) = run_multi_hop_submit(
                vec![
                    (2, "doc-B", "https://unrelated.example/landing"),
                    (5, "doc-C", hop2),
                ],
                "https://a.example/",
                &["https://a.example/search"],
                "get",
                "q",
                r#"window.__xbr.intentSearch("rust")"#,
            )
            .await;
            assert_ne!(
                r.as_ref().ok(),
                Some(&poll_navigated_result()),
                "later doc-C {hop2} after unrelated doc-B must NEVER return poll_navigated_result"
            );
            let err = r.expect_err("unproven multi-hop sequence must end in Err");
            assert!(err.contains("submit navigation unconfirmed"), "{err}");
            assert_eq!(setups, 1, "intentSearch never re-armed on new pages");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn submit_first_hop_wrong_or_missing_query_is_not_success() {
        for bad_url in [
            "https://a.example/search",
            "https://a.example/search?other=1",
        ] {
            let (r, setups) = run_multi_hop_submit(
                vec![(1, "doc-B", bad_url)],
                "https://a.example/",
                &["https://a.example/search"],
                "get",
                "q",
                r#"window.__xbr.intentSearch("rust")"#,
            )
            .await;
            assert!(r.is_err(), "wrong/missing query {bad_url} must fail: {r:?}");
            assert_eq!(setups, 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn submit_get_matching_query_and_post_prg_303_first_hop_succeed() {
        // Correct GET query (`+` decoded to space) matches submitted query.
        let (r, setups) = run_multi_hop_submit(
            vec![(1, "doc-B", "https://a.example/search?q=hello+world")],
            "https://a.example/",
            &["https://a.example/search"],
            "get",
            "q",
            r#"window.__xbr.intentSearch("hello world")"#,
        )
        .await;
        assert_eq!(r.unwrap(), poll_navigated_result());
        assert_eq!(setups, 1);

        // POST `/do-search` 303 → `/results?q=...`: no intermediate document
        // commits at `/do-search`; FIRST document is the PRG result URL with
        // our query token → accepted on first observation, never times out.
        let (r_post, setups_post) = run_multi_hop_submit(
            vec![(1, "doc-B", "https://a.example/results?q=rust")],
            "https://a.example/form",
            &["https://a.example/do-search"],
            "post",
            "q",
            r#"window.__xbr.intentSearch("rust")"#,
        )
        .await;
        assert_eq!(r_post.unwrap(), poll_navigated_result());
        assert_eq!(setups_post, 1);
    }

    #[test]
    fn key_probe_failures_and_non_objects_mark_untracked_with_error() {
        let r = json!({ "ok": true });
        // Eval Err -> tracked:false + probeError + error (for interaction
        // press_key_reaction_text), never an empty "unchanged" object.
        let out = merge_key_probe_result(&r, Err("keyProbe eval failed: timeout".into()));
        assert_eq!(out["tracked"], json!(false));
        assert_eq!(out["probeError"], json!("keyProbe eval failed: timeout"));
        assert_eq!(out["error"], json!("keyProbe eval failed: timeout"));
        assert!(out.get("domChanged").is_none() && out.get("urlChanged").is_none());
        assert_eq!(out["ok"], json!(true));

        // Original non-empty error on r is NOT overwritten; probeError keeps
        // the probe-specific diagnostic.
        let r_with_err = json!({ "ok": true, "error": "original bridge error" });
        let out_orig =
            merge_key_probe_result(&r_with_err, Err("keyProbe eval failed: boom".into()));
        assert_eq!(out_orig["error"], json!("original bridge error"));
        assert_eq!(out_orig["probeError"], json!("keyProbe eval failed: boom"));
        assert_eq!(out_orig["tracked"], json!(false));

        // Non-object results (including null and JSON strings that aren't objects)
        // also become explicit failures, never pass through unmarked.
        for bad in [json!(null), json!("null"), json!(42), json!([true])] {
            let out_bad = merge_key_probe_result(&r, Ok(bad));
            assert_eq!(out_bad["tracked"], json!(false), "{out_bad}");
            assert!(out_bad.get("probeError").and_then(|v| v.as_str()).is_some());
            assert!(out_bad.get("error").and_then(|v| v.as_str()).is_some());
        }

        // Healthy probe object still merges normally (bridge's tracked flag kept).
        let ok = merge_key_probe_result(
            &r,
            Ok(json!({ "urlChanged": false, "domChanged": true, "tracked": true })),
        );
        assert_eq!(ok["urlChanged"], json!(false));
        assert_eq!(ok["domChanged"], json!(true));
        assert_eq!(ok["tracked"], json!(true));
        assert!(ok.get("probeError").is_none() && ok.get("error").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn submit_takes_an_ordinary_outcome_like_an_action() {
        // No navigation: the promise settles and its value is the result.
        let page = Rc::new(RefCell::new(FakePage::new()));
        page.borrow_mut().pending_reads = 2;
        let r = poll_promise_with(PROMISE, 5000, PollMode::Submit, || false, adapter(&page))
            .await
            .unwrap();
        assert_eq!(r, json!({ "ready": true }));
        assert_eq!(page.borrow().setups, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn submit_counts_the_document_going_away_as_the_outcome() {
        // A search form submitted natively leaves the page before
        // intentSearch's promise can settle: the armed document vanishing IS
        // the success — not a timeout, and never a re-run on the results page.
        let page = Rc::new(RefCell::new(FakePage::new()));
        {
            let mut p = page.borrow_mut();
            p.pending_reads = u32::MAX;
            p.navigate_at = Some((1, "doc-B"));
            p.new_doc_settles = false;
        }
        let started = tokio::time::Instant::now();
        let r = poll_promise_with(
            PROMISE,
            3_600_000,
            PollMode::Submit,
            || false,
            adapter(&page),
        )
        .await
        .unwrap();
        assert_eq!(r, poll_navigated_result());
        assert!(r.get("error").is_none(), "not a failure envelope");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "settled on the first read of the new document, {:?}",
            started.elapsed()
        );
        assert_eq!(page.borrow().setups, 1, "an action is never re-run");
    }

    #[tokio::test(start_paused = true)]
    async fn submit_rides_out_the_navigation_commit_window() {
        // There is no script context while a navigation commits — the very
        // navigation that means success here — so failed reads after the arm
        // must not end the poll as an error.
        let page = Rc::new(RefCell::new(FakePage::new()));
        {
            let mut p = page.borrow_mut();
            p.pending_reads = u32::MAX;
            p.failing_reads = 4;
            p.navigate_at = Some((5, "doc-B"));
            p.new_doc_settles = false;
        }
        let r = poll_promise_with(PROMISE, 5000, PollMode::Submit, || false, adapter(&page))
            .await
            .unwrap();
        assert_eq!(r, poll_navigated_result());
        assert_eq!(page.borrow().setups, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_returns_the_cancelled_envelope_without_sitting_out_the_timeout() {
        let page = Rc::new(RefCell::new(FakePage::new()));
        page.borrow_mut().pending_reads = u32::MAX; // would never settle
                                                    // The stop flag comes in on the fourth tick check.
        let ticks = Cell::new(0u32);
        let cancelled = || {
            ticks.set(ticks.get() + 1);
            ticks.get() >= 4
        };
        let started = tokio::time::Instant::now();
        let r = poll_promise_with(
            PROMISE,
            3_600_000,
            PollMode::Wait,
            cancelled,
            adapter(&page),
        )
        .await
        .unwrap();
        assert_eq!(r, poll_cancelled_result());
        // Long before the hour-long deadline: three 100ms ticks.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "elapsed {:?}",
            started.elapsed()
        );
        assert_eq!(
            page.borrow().slot,
            serde_json::Value::Null,
            "slot cleaned up"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_rides_out_the_navigation_window_but_not_a_missing_bridge() {
        // A few evals fail while a navigation commits — the wait survives.
        let page = Rc::new(RefCell::new(FakePage::new()));
        page.borrow_mut().failing_evals = 3;
        let r = poll_promise_with(PROMISE, 5000, PollMode::Wait, || false, adapter(&page))
            .await
            .unwrap();
        assert_eq!(r, json!({ "ready": true }));

        // The bridge never shows up (the setup keeps throwing) → an Err once
        // the tolerance is used up, not a spin until the deadline.
        let page = Rc::new(RefCell::new(FakePage::new()));
        page.borrow_mut().failing_evals = u32::MAX;
        let err = poll_promise_with(PROMISE, 3_600_000, PollMode::Wait, || false, adapter(&page))
            .await
            .unwrap_err();
        assert_eq!(err, "eval timed out");
        assert_eq!(page.borrow().evals, POLL_MAX_EVAL_FAILURES);
    }

    #[tokio::test(start_paused = true)]
    async fn poll_times_out_with_the_error_envelope() {
        let page = Rc::new(RefCell::new(FakePage::new()));
        page.borrow_mut().pending_reads = u32::MAX;
        let r = poll_promise_with(PROMISE, 1000, PollMode::Wait, || false, adapter(&page))
            .await
            .unwrap();
        assert_eq!(r, json!({ "error": "timed out waiting for async result" }));
        assert_eq!(
            page.borrow().slot,
            serde_json::Value::Null,
            "slot cleaned up"
        );
    }

    /// H06 regression: a page reloading in every poll round (`!same_doc` on
    /// EVERY read, so `setup`/`read` succeed and reset `failures` to 0 while
    /// `docId` keeps changing) used to `continue` past BOTH the deadline check
    /// and `sleep` — an infinite, zero-delay IPC busy loop. It must now time out
    /// at the deadline and sleep on every re-arm round.
    #[tokio::test(start_paused = true)]
    async fn wait_rearming_on_continuous_reload_respects_deadline_and_sleeps() {
        let setups = Rc::new(std::cell::Cell::new(0u32));
        let reads = Rc::new(std::cell::Cell::new(0u32));
        let clears = Rc::new(std::cell::Cell::new(0u32));
        let (s2, r2, c2) = (setups.clone(), reads.clone(), clears.clone());
        let eval = move |script: String| {
            let s = s2.clone();
            let r = r2.clone();
            let c = c2.clone();
            async move {
                // Yield cooperatively like real IPC; with the loop's bottom
                // sleep virtual time advances by 100ms every round.
                tokio::task::yield_now().await;
                if script.starts_with("(window.__xbr.armSlot(") {
                    let n = s.get() + 1;
                    s.set(n);
                    return Ok(json!(format!("doc-arm-{n}")));
                }
                if script.starts_with("(function(){ var v = window.__xbr.getSlot(") {
                    let n = r.get() + 1;
                    r.set(n);
                    // A brand-new docId on EVERY read — never matches `current`.
                    return Ok(json!([format!("doc-reload-{n}"), serde_json::Value::Null]));
                }
                if script.starts_with("(window.__xbr.clearSlot(") {
                    c.set(c.get() + 1);
                    return Ok(json!("ok"));
                }
                Err(format!("unexpected script: {script}"))
            }
        };
        let started = tokio::time::Instant::now();
        let wall = std::time::Instant::now();
        // timeout_ms 1000 → internal deadline is 1000 + 4000 = 5000ms. Outer
        // guard is virtual-time 60s so a non-sleeping loop fails fast instead
        // of hanging.
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            poll_promise_with(PROMISE, 1000, PollMode::Wait, || false, eval),
        )
        .await
        .expect("continuous reload poll must finish (no infinite busy loop)")
        .unwrap();
        assert_eq!(r, json!({ "error": "timed out waiting for async result" }));
        assert_eq!(clears.get(), 1, "slot cleared once on timeout");
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(5000)
                && started.elapsed() < std::time::Duration::from_millis(5400),
            "deadline respected on virtual clock: {:?}",
            started.elapsed()
        );
        assert!(
            wall.elapsed() < std::time::Duration::from_secs(2),
            "virtual sleeps must not cost real wall-clock seconds: {:?}",
            wall.elapsed()
        );
        let s = setups.get();
        assert!(
            (45..=55).contains(&s),
            "expected ~50 paced 100ms re-arms over 5s, got {s} setups / {} reads",
            reads.get()
        );
    }

    /// H06: the `read` `Err` branch must ALSO stop at `deadline`, not only after
    /// `POLL_MAX_EVAL_FAILURES` (50) consecutive failures. With a 500ms budget
    /// (deadline = 500 + 4000 = 4500ms, ~45 ticks) and 100ms sleeps between
    /// failures, 50 failures are never reached.
    #[tokio::test(start_paused = true)]
    async fn read_errors_stop_at_deadline_before_failure_cap() {
        let reads = Rc::new(std::cell::Cell::new(0u32));
        let r2 = reads.clone();
        let eval = move |script: String| {
            let r = r2.clone();
            async move {
                if script.starts_with("(window.__xbr.armSlot(") {
                    return Ok(json!("doc-A"));
                }
                if script.starts_with("(function(){ var v = window.__xbr.getSlot(") {
                    r.set(r.get() + 1);
                    return Err("commit window".to_string());
                }
                if script.starts_with("(window.__xbr.clearSlot(") {
                    return Ok(json!("ok"));
                }
                Err(format!("unexpected script: {script}"))
            }
        };
        let res = poll_promise_with(PROMISE, 500, PollMode::Wait, || false, eval).await;
        // Either the read Err branch's deadline check returned Err(e), or the
        // top-of-loop deadline check right after the sleep returned the timeout
        // envelope — both are failure envelopes, never the settled value.
        match &res {
            Ok(v) => assert_eq!(v, &json!({ "error": "timed out waiting for async result" })),
            Err(e) => assert_eq!(e, "commit window"),
        }
        let n = reads.get();
        assert!(
            (40..POLL_MAX_EVAL_FAILURES).contains(&n),
            "read failures must stop at the deadline (~45), not 50 cap: {n}"
        );
    }

    // --- Cancellable click (M31) ----------------------------------------------

    #[test]
    fn click_cancelled_envelope_is_failure_and_flagged_cancelled() {
        let v = click_cancelled_result();
        assert_eq!(v.get("ok").and_then(|b| b.as_bool()), Some(false));
        assert_eq!(v.get("cancelled").and_then(|b| b.as_bool()), Some(true));
        assert!(
            v.get("error")
                .and_then(|e| e.as_str())
                .is_some_and(|s| !s.is_empty()),
            "error string required for action_checked callers: {v}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn click_sleep_slices_wake_promptly_when_cancel_flag_flips() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f2 = flag.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            f2.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let f3 = flag.clone();
        let flag_check = std::sync::Arc::new(move || f3.load(std::sync::atomic::Ordering::SeqCst));
        let never = std::sync::Arc::new(|| false);
        assert!(
            !click_sleep_cancellable(&never, 100).await,
            "full sleep completes when not cancelled"
        );
        let start = tokio::time::Instant::now();
        assert!(
            click_sleep_cancellable(&flag_check, 10_000).await,
            "long sleep aborts once flag flips"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "cancel observed within a 50ms slice, not after 10s: {:?}",
            start.elapsed()
        );
    }

    // --- real-input gating ----------------------------------------------------

    #[test]
    fn real_input_is_refused_while_a_modal_overlay_hides_the_content() {
        let state = WebviewManager::new();
        assert!(content_hidden_blocker(&state).is_none());
        *state.content_hidden.lock() = true;
        let why = content_hidden_blocker(&state).expect("overlay open must block real input");
        assert!(why.contains("弹层"), "{why}");
    }

    #[test]
    fn real_input_requires_the_active_tab() {
        let state = WebviewManager::new();
        assert!(
            real_input_blocker(&state, "t1").is_some(),
            "no active tab yet"
        );
        state.set_active_id("t1".into());
        assert_eq!(real_input_blocker(&state, "t1"), None);
        let why = real_input_blocker(&state, "t2").expect("background tab must be refused");
        assert!(why.contains("t2"), "{why}");
        // The overlay check wins regardless of which tab is targeted.
        *state.content_hidden.lock() = true;
        let why = real_input_blocker(&state, "t1").expect("overlay must block the active tab too");
        assert!(why.contains("弹层"), "{why}");
    }
}
