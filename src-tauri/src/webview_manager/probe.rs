//! Shared eval helpers and real-input probe sequences (click/hover).

use super::*;

// --- shared eval helper -----------------------------------------------------

/// The engine keeps the markers of the [`eval_webview`] calls that RAN on a
/// page in `window.__xbrEvalRan` (a plain `window` property — the bridge
/// object itself is frozen). This reads that list; several engine callers may
/// interleave their evals on one page, and a page that put something else
/// under that name must not break every eval.
const EVAL_MARKER_LIST: &str = "(Array.isArray(window.__xbrEvalRan) ? window.__xbrEvalRan : [])";

/// Wrap a script as ONE EXPRESSION so the engine gets its value back — what a
/// raw `ExecuteScript` returns — inside a 2-element envelope: `[0, value]` on
/// completion, `[2, message]` when it throws. Callers never see the envelope;
/// [`decode_script_result`] unwraps it.
///
/// The envelope exists because WebView2's `ExecuteScript` reports "the script
/// THREW" and "the script completed with `undefined` / `null`" identically —
/// the JSON text `null` with a success HRESULT (wry: "Exception is ignored
/// because of the limitation on windows") — so an unguarded
/// `JSON.stringify(window.__xbr.fill(..))` on a document without the bridge
/// came back as `Ok(null)` and flowed on as a successful no-result.
///
/// It has to be the parenthesized EXPRESSION, not the body of a function: a
/// function body discards its completion value (`(function(){ 1 + 1 })()` is
/// `undefined`), so that wrapper handed back `null` for every script,
/// `JSON.stringify(..)` results included. `eval(script)` would be the
/// faithful form, but a page CSP without `'unsafe-eval'` blocks it (the
/// host-injected script itself is exempt from CSP; an `eval` inside it is
/// not). Scripts that are not a single expression get a second attempt as
/// statements — see [`eval_webview`].
///
/// The script is preceded by this call's `marker`: a script that RAN but
/// whose value could not be serialized comes back as a bare `null` as well,
/// exactly like one that did not compile, and the marker is what tells the
/// two apart when deciding whether a retry may run the script again.
pub(crate) fn wrap_script(script: &str, marker: &str) -> String {
    format!(
        "window.__xbrEvalRan = {EVAL_MARKER_LIST}.concat({marker}).slice(-16); \
         (function(){{try{{return [0,(\n{script}\n)]}}catch(e){{return [2,(e&&e.message)||e]}}}})()",
        marker = js_string(marker)
    )
}

/// The second attempt of [`eval_webview`] for a script that is not a single
/// expression (statements, or several expressions separated by `;`): the
/// script becomes a function BODY. It runs, but a function body has no
/// completion value — the caller gets `null` whatever the last statement
/// evaluated to — and top-level `var`s are locals of that function, gone
/// when it returns (`window.x = …` keeps state across calls).
///
/// Guarded by the marker the expression form sets BEFORE running: if it is
/// already there, the first attempt did run (only its value failed to
/// serialize) and the script must not run a second time.
pub(crate) fn wrap_script_statements(script: &str, marker: &str) -> String {
    format!(
        "(function(){{\
         if({EVAL_MARKER_LIST}.indexOf({marker}) !== -1){{return [4,'not JSON-serializable']}}\
         try{{return [0,(function(){{\n{script}\n}})()]}}catch(e){{return [2,(e&&e.message)||e]}}}})()",
        marker = js_string(marker)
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
        (Some(4), Some(message)) => Err(format!(
            "页面脚本的返回值无法序列化为 JSON: {message}"
        )),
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

/// Run a JS script on a webview and return its value as parsed JSON.
///
/// The script is normally a single EXPRESSION (`JSON.stringify(..)`, a call,
/// an IIFE) and its value is the result. Scripts made of statements — or
/// several expressions separated by `;` — cannot compile in that form: a
/// compile error never runs anything, so the bare `null` it produces is safe
/// to answer with ONE retry as a function body (see
/// [`wrap_script_statements`]), which runs the script and yields `null`.
/// A `null` that is NOT a compile error (the script ran, its value just
/// cannot become JSON) is recognised by the marker and reported as an error
/// instead of running the script twice.
pub(crate) async fn eval_webview(webview: &Webview, expr: &str) -> Result<serde_json::Value, String> {
    let marker = uuid::Uuid::new_v4().simple().to_string();
    let raw = eval_raw(webview, &wrap_script(expr, &marker)).await?;
    if !is_dead_result(&raw) {
        return decode_script_result(&raw);
    }
    let raw = eval_raw(webview, &wrap_script_statements(expr, &marker)).await?;
    decode_script_result(&raw)
}

/// Unwrap one JSON-stringification layer. WebView2 serializes a script's
/// STRING result as a JSON string, so `JSON.stringify(window.__xbr.f())`
/// comes back as `Value::String` containing the encoded JSON. Callers that
/// expect an OBJECT (extract/get_state/…) must unwrap once — `.get("text")`
/// on the wrapped string is always None and silently returned ""/empty.
pub(crate) fn unwrap_json_string(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(&s)
            .unwrap_or(serde_json::Value::String(s)),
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
    poll_promise(webview, promise_expr, timeout_ms, PollMode::Action, || false).await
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
/// (never re-run on the next page), but the document it was armed on
/// disappearing is the outcome ([`poll_navigated_result`]) rather than
/// `timeout_ms` of polling a slot that died with its document.
pub(crate) async fn eval_promise_poll_submit(
    webview: &Webview,
    promise_expr: &str,
    timeout_ms: u64,
) -> Result<serde_json::Value, String> {
    poll_promise(webview, promise_expr, timeout_ms, PollMode::Submit, || false).await
}

/// What [`eval_promise_poll_submit`] returns when the armed document went
/// away: the action took effect as far as the engine can tell.
pub(crate) fn poll_navigated_result() -> serde_json::Value {
    serde_json::json!({ "ok": true, "navigated": true })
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
    /// Armed once like `Action`; the armed document disappearing is the
    /// outcome. Rides out eval failures like `Wait` — the commit window of
    /// the very navigation that spells success has no script context.
    Submit,
}

/// Script that ARMS a wait: clears the slot, starts `promise_expr`, and routes
/// its outcome (the value, or the error it rejected with) into that slot.
/// Completes with the bridge's per-document id, which the poll records to
/// tell "still pending" apart from "the page navigated and the slot is gone".
///
/// One comma EXPRESSION on purpose: the three steps as `;`-separated
/// statements would only run in `eval_webview`'s statement form, which has
/// no completion value — the document id would never come back.
pub(crate) fn promise_poll_setup(slot: &str, promise_expr: &str) -> String {
    let slot = serde_json::to_string(slot).unwrap_or_else(|_| "\"_waitSlot\"".into());
    format!(
        "(window.__xbr.setSlot({slot}, null), ({promise_expr})\
         .then(function(r){{ window.__xbr.setSlot({slot}, {{ _xbrDone: true, value: r }}); }})\
         .catch(function(e){{ window.__xbr.setSlot({slot}, {{ _xbrDone: true, value: {{ error: (e && e.message) || e }} }}); }}), \
         window.__xbr.docId)"
    )
}

/// Script that READS a wait slot: `[docId, value]`, the value being `null`
/// while the promise is still pending — a raw JS `null` is exactly the "keep
/// waiting" condition of the poll loop. The settled side is an ENVELOPE
/// object (`{ _xbrDone, value }`), which keeps a promise that resolved to
/// `undefined`/`null`/`false` distinct from "not settled" (and avoids the
/// double-encoding trap of stringifying the payload).
pub(crate) fn promise_poll_read(slot: &str) -> String {
    let slot = serde_json::to_string(slot).unwrap_or_else(|_| "\"_waitSlot\"".into());
    format!(
        "(function(){{ var v = window.__xbr.getSlot({slot}); \
         return [window.__xbr.docId, v === undefined ? null : v]; }})()"
    )
}

/// Script that drops a wait slot — waits are frequent, and without this they
/// would sit in the page's store for its whole lifetime. An expression too,
/// so it runs in `eval_webview`'s first attempt.
pub(crate) fn promise_poll_clear(slot: &str) -> String {
    let slot = serde_json::to_string(slot).unwrap_or_else(|_| "\"_waitSlot\"".into());
    format!("(window.__xbr.clearSlot({slot}), 'ok')")
}

async fn poll_promise(
    webview: &Webview,
    promise_expr: &str,
    timeout_ms: u64,
    mode: PollMode,
    cancelled: impl Fn() -> bool,
) -> Result<serde_json::Value, String> {
    poll_promise_with(promise_expr, timeout_ms, mode, cancelled, |script: String| {
        let wv = webview.clone();
        async move { eval_webview(&wv, &script).await }
    })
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
    // tokio::time::Instant (not std) so tests can fast-forward the poll ticks.
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_millis(timeout_ms.saturating_add(4000));
    // The document the current arm lives on (the bridge's per-document id);
    // None = not armed. Action mode arms exactly once and then keeps its first
    // value for the whole poll, whatever the page does afterwards.
    let mut armed_doc: Option<String> = None;
    let mut failures: u32 = 0;
    loop {
        if mode == PollMode::Wait && cancelled() {
            let _ = eval(clear.clone()).await;
            return Ok(poll_cancelled_result());
        }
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
                    if failures >= POLL_MAX_EVAL_FAILURES || tokio::time::Instant::now() > deadline {
                        return Err(e);
                    }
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
                            // …which is this mode's success: nothing to
                            // clear on the page that went away.
                            return Ok(poll_navigated_result());
                        }
                        // Re-arm on the new one (Wait mode only — see
                        // eval_promise_poll_wait).
                        armed_doc = None;
                        continue;
                    }
                    if settled != serde_json::Value::Null {
                        // Unwrap the envelope; a late promise resolution
                        // re-creating the (now cleared) slot is harmless.
                        let _ = eval(clear.clone()).await;
                        return Ok(settled.get("value").cloned().unwrap_or(serde_json::Value::Null));
                    }
                }
                Err(e) => {
                    if mode == PollMode::Action {
                        return Err(e);
                    }
                    failures += 1;
                    if failures >= POLL_MAX_EVAL_FAILURES {
                        return Err(e);
                    }
                }
            }
        }
        if tokio::time::Instant::now() > deadline {
            let _ = eval(clear.clone()).await;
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
    p.get("urlChanged").and_then(|v| v.as_bool()).unwrap_or(false)
        || p.get("targetGone").and_then(|v| v.as_bool()).unwrap_or(false)
        || (click_probe_tracked(p)
            && p.get("domChanged").and_then(|v| v.as_bool()).unwrap_or(false))
        || p.get("stateChanged").and_then(|v| v.as_bool()).unwrap_or(false)
}

pub(crate) async fn click_with_probe(
    state: &WebviewManager,
    webview: &Webview,
    tab_id: &str,
    eid: &str,
) -> Result<serde_json::Value, String> {
    // eval_webview returns JSON.stringify() output as a *string* value (the
    // WebView2 result is itself JSON-encoded), so unwrap one layer before
    // inspecting the ok/error fields.
    fn unwrap(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s)
                .unwrap_or_else(|_| v.clone()),
            _ => v.clone(),
        }
    }
    // Pre-action wait (Playwright-style auto-wait): an SPA transition may not
    // have mounted/enabled the element yet, or a loading overlay still covers
    // it. Retry the click for up to ~2s instead of failing on the first
    // millisecond the id happened to resolve to a not-ready element.
    let mut r = unwrap(&eval_webview(webview, &format!("JSON.stringify(window.__xbr.click({}))", eid)).await?);
    let mut waited = 0u64;
    while !r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let err = r.get("error").and_then(|v| v.as_str()).unwrap_or("");
        let retryable = err.contains("not found")
            || err.contains("disabled")
            || err.contains("covered");
        if !retryable || waited >= 2000 {
            return Ok(r);
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        waited += 150;
        r = unwrap(&eval_webview(webview, &format!("JSON.stringify(window.__xbr.click({}))", eid)).await?);
    }
    // Adaptive effect probe: check at 300ms, then poll every 250ms up to
    // 1500ms total. A fixed 300ms window misreads slow SPA renders as "no
    // visible effect" and needlessly escalates to a real OS-level click.
    //
    // `focused` is deliberately NOT an effect signal: the synthetic click
    // focuses the target itself, so it is tautologically true for every
    // focusable element and used to silence the real-input fallback on the
    // exact buttons/links it exists for. Real effects = url/nav change, target
    // gone, DOM mutation, or native-state change (checked/value/selected…).
    let tracked = |p: &serde_json::Value| click_probe_tracked(p);
    let probe = |p: &serde_json::Value| click_probe_effect(p);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut p = unwrap(&eval_webview(
        webview,
        &format!("JSON.stringify(window.__xbr.clickProbe({}))", eid),
    )
    .await?);
    let mut probed = 300u64;
    while !probe(&p) && tracked(&p) && probed < 1500 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        probed += 250;
        p = unwrap(&eval_webview(
            webview,
            &format!("JSON.stringify(window.__xbr.clickProbe({}))", eid),
        )
        .await?);
    }
    // Only escalate to a REAL OS click when the DOM tracker actually ran: an
    // untracked probe cannot prove "no effect", and escalating on it double-
    // clicked buttons that had already opened a dialog/menu.
    if !probe(&p) && tracked(&p) && real_input_blocker(state, tab_id).is_none() {
        // Real-input fallback (see doc comment). real_input_blocker requires
        // the ACTIVE tab and refuses while a chrome modal overlay hides the
        // content (every webview is parked off-screen then, so the computed
        // screen point would land on the overlay's own controls).
        // ensure_foreground verifies the switch actually happened before any
        // input is sent, so a refused foreground switch aborts instead of
        // clicking another app.
        // elementCenter now reports VIEWPORT coordinates → convert without
        // scroll subtraction.
        let c = unwrap(
            &eval_webview(
                webview,
                &format!("JSON.stringify(window.__xbr.elementCenter({}))", eid),
            )
            .await
            .unwrap_or_default(),
        );
        if let (Some(cx), Some(cy)) = (
            c.get("x").and_then(|v| v.as_f64()),
            c.get("y").and_then(|v| v.as_f64()),
        ) {
            if let Ok((sx, sy)) = crate::agent::input::viewport_to_screen(state, webview, tab_id, cx, cy).await {
                // The real-input calls sleep between events — run them on the
                // blocking pool, not on this tokio worker.
                let wv2 = webview.clone();
                let clicked = crate::agent::input::blocking_input(move || {
                    crate::agent::input::ensure_foreground(&wv2)?;
                    crate::agent::input::mouse_click_at(sx, sy, "left")
                })
                .await
                .is_ok();
                if clicked {
                    // Same adaptive window after the real click.
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    p = unwrap(&eval_webview(
                        webview,
                        &format!("JSON.stringify(window.__xbr.clickProbe({}))", eid),
                    )
                    .await?);
                    let mut probed = 300u64;
                    while !probe(&p) && probed < 1500 {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        probed += 250;
                        p = unwrap(&eval_webview(
                            webview,
                            &format!("JSON.stringify(window.__xbr.clickProbe({}))", eid),
                        )
                        .await?);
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

/// Dispatch a key through the bridge, then probe what it observably changed.
///
/// A synthetic key event only runs what the page LISTENS for, so "pressed X"
/// was never evidence that anything happened — `press_key` used to report
/// success unconditionally. The probe adds `urlChanged` / `domChanged` after a
/// short window so callers can say "no visible change" instead.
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
    let r = unwrap(
        &eval_webview(
            webview,
            &format!("JSON.stringify(window.__xbr.pressKey({}))", key_json),
        )
        .await?,
    );
    if r.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(r);
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let p = unwrap(
        &eval_webview(webview, "JSON.stringify(window.__xbr.keyProbe())")
            .await
            .unwrap_or_default(),
    );
    if let (Some(mut obj), Some(probe)) = (r.as_object().cloned(), p.as_object().cloned()) {
        for (k, v) in probe {
            obj.insert(k, v);
        }
        return Ok(serde_json::Value::Object(obj));
    }
    Ok(r)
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
            serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s)
                .unwrap_or_else(|_| v.clone()),
            _ => v.clone(),
        }
    }
    let r = unwrap(&eval_webview(
        webview,
        &format!("JSON.stringify(window.__xbr.hover({}))", eid),
    ).await?);
    if r.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(r);
    }
    let probe = |p: &serde_json::Value| {
        p.get("revealed").and_then(|v| v.as_bool()).unwrap_or(false)
            || p.get("expandedChanged").and_then(|v| v.as_bool()).unwrap_or(false)
            || p.get("urlChanged").and_then(|v| v.as_bool()).unwrap_or(false)
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut p = unwrap(&eval_webview(
        webview,
        &format!("JSON.stringify(window.__xbr.hoverProbe({}, true))", eid),
    ).await?);
    let mut probed = 300u64;
    while !probe(&p) && probed < 1500 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        probed += 250;
        p = unwrap(&eval_webview(
            webview,
            &format!("JSON.stringify(window.__xbr.hoverProbe({}, true))", eid),
        ).await?);
    }
    if !probe(&p) && real_input_blocker(state, tab_id).is_none() {
        // Real-move fallback: a genuine OS pointer actually triggers CSS
        // :hover, which synthetic events structurally cannot. elementCenter
        // reports VIEWPORT coordinates → viewport_to_screen.
        let c = unwrap(
            &eval_webview(
                webview,
                &format!("JSON.stringify(window.__xbr.elementCenter({}))", eid),
            )
            .await
            .unwrap_or_default(),
        );
        if let (Some(cx), Some(cy)) = (
            c.get("x").and_then(|v| v.as_f64()),
            c.get("y").and_then(|v| v.as_f64()),
        ) {
            if let Ok((sx, sy)) = crate::agent::input::viewport_to_screen(state, webview, tab_id, cx, cy).await {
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
                    p = unwrap(&eval_webview(
                        webview,
                        &format!("JSON.stringify(window.__xbr.hoverProbe({}, true))", eid),
                    ).await?);
                    let mut probed = 300u64;
                    while !probe(&p) && probed < 1500 {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        probed += 250;
                        p = unwrap(&eval_webview(
                            webview,
                            &format!("JSON.stringify(window.__xbr.hoverProbe({}, true))", eid),
                        ).await?);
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
            serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s)
                .unwrap_or_else(|_| v.clone()),
            _ => v.clone(),
        }
    }
    let mut r = unwrap(&eval_webview(
        webview,
        &format!("JSON.stringify(window.__xbr.doubleClick({}))", eid),
    ).await?);
    let mut waited = 0u64;
    while !r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let err = r.get("error").and_then(|v| v.as_str()).unwrap_or("");
        let retryable = err.contains("not found")
            || err.contains("disabled")
            || err.contains("covered");
        if !retryable || waited >= 2000 {
            return Ok(r);
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        waited += 150;
        r = unwrap(&eval_webview(
            webview,
            &format!("JSON.stringify(window.__xbr.doubleClick({}))", eid),
        ).await?);
    }
    let tracked = |p: &serde_json::Value| click_probe_tracked(p);
    let probe = |p: &serde_json::Value| click_probe_effect(p);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut p = unwrap(&eval_webview(
        webview,
        &format!("JSON.stringify(window.__xbr.clickProbe({}))", eid),
    ).await?);
    let mut probed = 300u64;
    while !probe(&p) && tracked(&p) && probed < 1500 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        probed += 250;
        p = unwrap(&eval_webview(
            webview,
            &format!("JSON.stringify(window.__xbr.clickProbe({}))", eid),
        ).await?);
    }
    if !probe(&p) && tracked(&p) && real_input_blocker(state, tab_id).is_none() {
        let c = unwrap(
            &eval_webview(
                webview,
                &format!("JSON.stringify(window.__xbr.elementCenter({}))", eid),
            )
            .await
            .unwrap_or_default(),
        );
        if let (Some(cx), Some(cy)) = (
            c.get("x").and_then(|v| v.as_f64()),
            c.get("y").and_then(|v| v.as_f64()),
        ) {
            if let Ok((sx, sy)) = crate::agent::input::viewport_to_screen(state, webview, tab_id, cx, cy).await {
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
                    p = unwrap(&eval_webview(
                        webview,
                        &format!("JSON.stringify(window.__xbr.clickProbe({}))", eid),
                    ).await?);
                    let mut probed = 300u64;
                    while !probe(&p) && probed < 1500 {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        probed += 250;
                        p = unwrap(&eval_webview(
                            webview,
                            &format!("JSON.stringify(window.__xbr.clickProbe({}))", eid),
                        ).await?);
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
    }

    // --- eval envelope --------------------------------------------------------

    #[test]
    fn expression_wrapper_parenthesizes_the_script_and_marks_the_call() {
        let wrapped = wrap_script("JSON.stringify({a: 1})", "m1");
        assert!(
            wrapped.starts_with(
                "window.__xbrEvalRan = (Array.isArray(window.__xbrEvalRan) ? window.__xbrEvalRan : [])\
                 .concat(\"m1\").slice(-16); \
                 (function(){try{return [0,(\n"
            ),
            "{wrapped}"
        );
        assert!(
            wrapped.ends_with("\n)]}catch(e){return [2,(e&&e.message)||e]}})()"),
            "{wrapped}"
        );
        // The script sits between the parentheses VERBATIM: it must compile as
        // one expression for its value to come back.
        assert!(wrapped.contains("\nJSON.stringify({a: 1})\n"), "{wrapped}");
        // A trailing line comment must not swallow the wrapper's closing paren.
        assert!(wrap_script("1 + 1 // note", "m").contains("1 + 1 // note\n)"));
        // The marker crosses into the script as a string literal.
        assert!(wrap_script("1", "a\"b").contains(r#"concat("a\"b")"#));
    }

    #[test]
    fn statement_wrapper_refuses_to_run_an_already_executed_script() {
        let wrapped = wrap_script_statements("var a = 1; a + 1", "m2");
        assert!(
            wrapped.starts_with(
                "(function(){if((Array.isArray(window.__xbrEvalRan) ? window.__xbrEvalRan : [])\
                 .indexOf(\"m2\") !== -1){return [4,'not JSON-serializable']}"
            ),
            "{wrapped}"
        );
        assert!(
            wrapped.ends_with("\n})()]}catch(e){return [2,(e&&e.message)||e]}})()"),
            "{wrapped}"
        );
        assert!(wrapped.contains("(function(){\nvar a = 1; a + 1\n})()"), "{wrapped}");
    }

    #[test]
    fn decode_keeps_legal_null_and_turns_throws_into_errors() {
        assert_eq!(
            decode_script_result(r#"[0,{"ok":true}]"#).unwrap(),
            json!({"ok": true})
        );
        assert_eq!(decode_script_result(r#"[0,"text"]"#).unwrap(), json!("text"));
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
        assert!(
            decode_script_result(r#"[2,{"code":7}]"#)
                .unwrap_err()
                .contains("{\"code\":7}")
        );
        // Ran, but the value cannot become JSON — an error, not a silent null.
        assert!(
            decode_script_result(r#"[4,"not JSON-serializable"]"#)
                .unwrap_err()
                .contains("无法序列化")
        );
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
    /// last statement evaluated to — which no string assertion on the wrapper
    /// can see. So the REAL wrapper output is executed by the engine the
    /// pages run on (V8, through `node`) and its raw answers go through the
    /// real [`decode_script_result`]. Skipped where `node` is absent: a
    /// Rust-only environment must not fail over a missing tool.
    #[test]
    fn wrappers_hand_back_real_values_through_a_real_js_engine() {
        let Some(out) = run_in_node(&node_program([
            // An expression script: its value, verbatim.
            NodeCase {
                script: "JSON.stringify({a: 1, s: 'x;y // z'})",
                ..NodeCase::default()
            },
            // Trailing line comment, statement keywords inside strings.
            NodeCase { script: "1 + 1 // note", ..NodeCase::default() },
            // Legal empty completions are results, not "nothing ran".
            NodeCase { script: "typeof nope === 'undefined' ? undefined : 1", ..NodeCase::default() },
            NodeCase { script: "null", ..NodeCase::default() },
            // An IIFE — the shape of the wait-slot read.
            NodeCase {
                script: "(function(){ var v = 1; return ['doc', v === undefined ? null : v]; })()",
                ..NodeCase::default()
            },
            // Threw → the message.
            NodeCase { script: "missing_function()", ..NodeCase::default() },
            // Statements (and `;`-separated expressions): not an expression,
            // run by the second attempt, value not observable.
            NodeCase { script: "var a = 1; a + 1", ..NodeCase::default() },
            NodeCase {
                script: "window.__code = window.__code || {}; 'ok'",
                probe: Some("typeof window.__code"),
            },
            // A syntax error in both forms.
            NodeCase { script: "foo(", ..NodeCase::default() },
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
            json!("{\"a\":1,\"s\":\"x;y // z\"}"),
            "an expression script returns its value"
        );
        assert_eq!(value(1).unwrap(), json!(2));
        assert_eq!(value(2).unwrap(), serde_json::Value::Null);
        assert_eq!(value(3).unwrap(), serde_json::Value::Null);
        assert_eq!(value(4).unwrap(), json!(["doc", 1]));
        assert!(value(5).unwrap_err().contains("missing_function is not defined"));
        assert_eq!(value(6).unwrap(), serde_json::Value::Null, "statements ran, value unobservable");
        assert_eq!(value(7).unwrap(), serde_json::Value::Null);
        assert!(value(8).unwrap_err().contains("未能执行"), "syntax error in both forms");
        let unserializable = value(9).unwrap_err();
        assert!(unserializable.contains("无法序列化"), "{unserializable}");
        // The side effects: the statement script ran once, the unserializable
        // one was not repeated.
        let probes = out["probes"].as_array().expect("probes");
        assert_eq!(probes[0], json!("object"), "`window.__code` was created by the statements");
        assert_eq!(probes[1], json!(1), "the unserializable script ran exactly once");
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
    fn node_program(cases: impl IntoIterator<Item = NodeCase>) -> String {
        // `window` is the browser global the wrappers keep their marker on.
        let mut program = String::from(
            "globalThis.window = globalThis; globalThis.ran = 0; \
             globalThis.cyclic = {}; cyclic.self = cyclic; \
             var raws = [], probes = []; \
             function run(src) { try { return JSON.stringify(eval(src)); } catch (e) { return 'null'; } } \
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
        program.push_str("console.log(JSON.stringify({ raws: raws, probes: probes }));");
        program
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
        // Regression: the scripts used to read/write `window.__xbr[slot]` on
        // the FROZEN bridge object. The write silently did nothing (sloppy
        // mode), so every wait polled an undefined property until it timed out.
        for script in [&setup, &read, &clear] {
            assert!(!script.contains("window.__xbr["), "{script}");
        }
        // ONE expression each: only that form hands a value back through
        // `eval_webview` (see `wrap_script`), and the setup's value is the
        // document id the poll records.
        assert!(
            setup.starts_with(r#"(window.__xbr.setSlot("_waitSlot_abc", null), (window.__xbr.waitForLoad(5)).then("#),
            "{setup}"
        );
        assert!(
            setup.contains(
                r#".then(function(r){ window.__xbr.setSlot("_waitSlot_abc", { _xbrDone: true, value: r }); })"#
            ),
            "{setup}"
        );
        // A rejection is reported through the same slot instead of vanishing.
        assert!(
            setup.contains(r#".catch(function(e){ window.__xbr.setSlot("_waitSlot_abc", { _xbrDone: true, value: { error: (e && e.message) || e } }); })"#),
            "{setup}"
        );
        assert!(setup.ends_with("), window.__xbr.docId)"), "{setup}");
        assert!(
            read.contains(r#"window.__xbr.getSlot("_waitSlot_abc")"#) && read.contains("window.__xbr.docId"),
            "{read}"
        );
        assert_eq!(clear, r#"(window.__xbr.clearSlot("_waitSlot_abc"), 'ok')"#);
    }

    /// The poll scripts against a page double in a REAL engine: the setup's
    /// value is the document id, the read reports the pending slot as `null`
    /// and the settled one as the envelope, and the clear empties it again.
    /// Same node requirement as the wrapper test above.
    #[test]
    fn poll_scripts_drive_a_slot_store_through_a_real_js_engine() {
        let slot = "_waitSlot_node";
        let program = format!(
            "globalThis.window = globalThis; \
             var slots = {{}}; \
             window.__xbr = {{ docId: 'doc-1', \
               setSlot: function (n, v) {{ slots[n] = v; }}, \
               getSlot: function (n) {{ return slots[n]; }}, \
               clearSlot: function (n) {{ delete slots[n]; }} }}; \
             var raws = []; function run(src) {{ return JSON.stringify(eval(src)); }} \
             raws.push(run({})); \
             Promise.resolve().then(function () {{ \
               raws.push(run({})); raws.push(run({})); raws.push(run({})); \
               console.log(JSON.stringify(raws)); \
             }});",
            js_string(&wrap_script(&promise_poll_setup(slot, "Promise.resolve({ready: true})"), "a")),
            js_string(&wrap_script(&promise_poll_read(slot), "b")),
            js_string(&wrap_script(&promise_poll_clear(slot), "c")),
            js_string(&wrap_script(&promise_poll_read(slot), "d")),
        );
        let Some(raws) = run_in_node(&program) else {
            return;
        };
        let raws = raws.as_array().expect("raws");
        assert_eq!(raws.len(), 4, "{raws:?}");
        assert_eq!(decode_script_result(raws[0].as_str().unwrap()).unwrap(), json!("doc-1"));
        assert_eq!(
            decode_script_result(raws[1].as_str().unwrap()).unwrap(),
            json!(["doc-1", { "_xbrDone": true, "value": { "ready": true } }])
        );
        assert_eq!(decode_script_result(raws[2].as_str().unwrap()).unwrap(), json!("ok"));
        assert_eq!(
            decode_script_result(raws[3].as_str().unwrap()).unwrap(),
            json!(["doc-1", null]),
            "a cleared slot reads as pending again"
        );
    }

    #[test]
    fn poll_scripts_embed_the_slot_as_a_quoted_literal() {
        // The slot is engine-generated (a UUID), but it crosses into JS as a
        // JSON string literal regardless — nothing in it can break out.
        let setup = promise_poll_setup("a\"b", "Promise.resolve(1)");
        assert!(setup.contains(r#"setSlot("a\"b", null)"#), "{setup}");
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
        if script.starts_with("(window.__xbr.setSlot(") {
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

    type BoxEval = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<serde_json::Value, String>>>,
    >;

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
        assert_eq!(r, json!({ "ready": true }), "the wait settles on the NEW document");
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
        let r = poll_promise_with(PROMISE, 3_600_000, PollMode::Submit, || false, adapter(&page))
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
        let r = poll_promise_with(PROMISE, 3_600_000, PollMode::Wait, cancelled, adapter(&page))
            .await
            .unwrap();
        assert_eq!(r, poll_cancelled_result());
        // Long before the hour-long deadline: three 100ms ticks.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "elapsed {:?}",
            started.elapsed()
        );
        assert_eq!(page.borrow().slot, serde_json::Value::Null, "slot cleaned up");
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
        assert_eq!(page.borrow().slot, serde_json::Value::Null, "slot cleaned up");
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
        assert!(real_input_blocker(&state, "t1").is_some(), "no active tab yet");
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
