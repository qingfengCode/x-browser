//! Shared eval helpers and real-input probe sequences (click/hover).

use super::*;

// --- shared eval helper -----------------------------------------------------

/// Run a JS expression on a webview and return the parsed JSON value.
pub(crate) async fn eval_webview(webview: &Webview, expr: &str) -> Result<serde_json::Value, String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    // parking_lot (sync, non-tokio) because the eval callback is sync.
    let tx = std::sync::Arc::new(parking_lot::Mutex::new(Some(tx)));
    let tx_clone = tx.clone();
    webview
        .eval_with_callback(expr, move |result: String| {
            if let Some(sender) = tx_clone.lock().take() {
                let _ = sender.send(result);
            }
        })
        .map_err(|e| e.to_string())?;
    let raw = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
        .await
        .map_err(|_| "eval timed out".to_string())?
        .map_err(|e| e.to_string())?;
    // Strict parse: WebView2 serializes script results as JSON, so a non-JSON
    // payload means the script threw / the bridge is missing — masking that
    // as a plain string used to let broken evals flow on as "success".
    serde_json::from_str::<serde_json::Value>(&raw).map_err(|e| {
        format!(
            "eval 结果不是有效 JSON（{}）: {}",
            e,
            crate::truncate_utf8(&raw, 200)
        )
    })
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
/// The promise's result is stashed in a unique `window.__xbr.<slot>` property
/// and polled until set (or the deadline passes). `promise_expr` must be a JS
/// expression evaluating to a Promise, e.g. `window.__xbr.waitForLoad(10000)`.
pub(crate) async fn eval_promise_poll(
    webview: &Webview,
    promise_expr: &str,
    timeout_ms: u64,
) -> Result<serde_json::Value, String> {
    // Per-waiter slot name: concurrent waiters (an MCP session alongside a UI
    // agent run, two chat turns) used to share one `window.__xbr._waitSlot`
    // and overwrite each other's results — one run could consume the other's
    // "found"/"loaded" outcome. A unique slot per call isolates them. The
    // slot name is embedded as a JSON STRING LITERAL: the old
    // `setup.replace("_waitSlot", slot)` rewrote the whole script including
    // any selector the caller embedded, silently breaking waits for
    // `[data-testid="_waitSlot"]`-style elements.
    let slot = format!("_waitSlot_{}", uuid::Uuid::new_v4().simple());
    let slot_lit = serde_json::to_string(&slot).unwrap_or_else(|_| "\"_waitSlot\"".into());
    // The handler stashes an ENVELOPE OBJECT ({ _xbrDone, value }) instead of
    // JSON.stringify'd text. Storing raw values sidesteps the double-encoding
    // trap (a string result already arrives as Value::String on the read side,
    // so stringifying the payload first wraps it one layer too many), and the
    // envelope keeps resolved `undefined`/`null`/boolean results distinct from
    // the "still pending" sentinel (JS null). The poll expression reads the
    // slot WITHOUT JSON.stringify: a raw JS null comes back as Value::Null,
    // which is exactly the "keep waiting" condition below.
    let setup = format!(
        "window.__xbr[{}] = null; ({}).then(function(r){{ window.__xbr[{}] = {{ _xbrDone: true, value: r }}; }}).catch(function(e){{ window.__xbr[{}] = {{ _xbrDone: true, value: {{ error: String(e && e.message || e) }} }}; }}); 'started'",
        slot_lit, promise_expr, slot_lit, slot_lit
    );
    eval_webview(webview, &setup).await?;
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_millis(timeout_ms.saturating_add(4000));
    loop {
        let slot_val = eval_webview(webview, &format!("window.__xbr[{}]", slot_lit)).await?;
        if slot_val != serde_json::Value::Null {
            // Clean the per-waiter slot up — they used to accumulate on the
            // page forever across long agent runs.
            let _ = eval_webview(webview, &format!("delete window.__xbr[{}]; 'ok'", slot_lit)).await;
            // Unwrap the envelope; a late promise resolution re-creating the
            // (now deleted) slot property is a harmless leftover on __xbr.
            return Ok(slot_val.get("value").cloned().unwrap_or(serde_json::Value::Null));
        }
        if std::time::Instant::now() > deadline {
            let _ = eval_webview(webview, &format!("delete window.__xbr[{}]; 'ok'", slot_lit)).await;
            return Ok(serde_json::json!({ "error": "timed out waiting for async result" }));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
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
    let probe = |p: &serde_json::Value| {
        p.get("urlChanged").and_then(|v| v.as_bool()).unwrap_or(false)
            || p.get("targetGone").and_then(|v| v.as_bool()).unwrap_or(false)
            || p.get("domChanged").and_then(|v| v.as_bool()).unwrap_or(false)
            || p.get("stateChanged").and_then(|v| v.as_bool()).unwrap_or(false)
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut p = unwrap(&eval_webview(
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
    if !probe(&p) && state.active_id().as_deref() == Some(tab_id) {
        // Real-input fallback (see doc comment). ensure_foreground verifies
        // the switch actually happened before any input is sent, so a refused
        // foreground switch aborts instead of clicking another app.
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
                if crate::agent::input::ensure_foreground(webview).is_ok()
                    && crate::agent::input::mouse_click_at(sx, sy, "left").is_ok()
                {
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
    if !probe(&p) && state.active_id().as_deref() == Some(tab_id) {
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
                if crate::agent::input::ensure_foreground(webview).is_ok()
                    && crate::agent::input::mouse_move_to(sx, sy).is_ok()
                {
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
    let probe = |p: &serde_json::Value| {
        p.get("urlChanged").and_then(|v| v.as_bool()).unwrap_or(false)
            || p.get("targetGone").and_then(|v| v.as_bool()).unwrap_or(false)
            || p.get("domChanged").and_then(|v| v.as_bool()).unwrap_or(false)
            || p.get("stateChanged").and_then(|v| v.as_bool()).unwrap_or(false)
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut p = unwrap(&eval_webview(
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
    if !probe(&p) && state.active_id().as_deref() == Some(tab_id) {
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
                if crate::agent::input::ensure_foreground(webview).is_ok() {
                    // Two real clicks with a short gap — how the OS delivers
                    // an actual double click. Both land on the EXACT same point
                    // (no per-click jitter): Windows' double-click hit-test
                    // window is ~4px around the first click, so jittered
                    // clicks would register as two single clicks.
                    let mut ok = crate::agent::input::mouse_click_at_fixed(sx, sy, "left").is_ok();
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    ok = crate::agent::input::mouse_click_at_fixed(sx, sy, "left").is_ok() && ok;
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
