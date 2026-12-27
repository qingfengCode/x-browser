//! Tab screenshot capture.
//!
//! Captures the rendered content of the active tab's webview as a PNG. Used for
//! AI test visual regression and security evidence capture.
//!
//! Approach by platform:
//! - **Windows**: capture the main window's HWND (the active tab's webview fills
//!   its client area) via `PrintWindow` with `PW_RENDERFULLCONTENT` (0x2) — the
//!   documented workaround for hardware-accelerated WebView2 surfaces, which
//!   plain `BitBlt` renders as black. The target DC is a GDI+ bitmap's HDC:
//!   WebView2's WM_PRINT rendering silently fails (PrintWindow returns FALSE and
//!   nothing is drawn) on plain `CreateDIBSection` DCs in RDP/remote sessions,
//!   while the same call into a GDI+ HDC renders correctly. When PrintWindow
//!   still comes back all-black, fall back to a screen-DC grab of the window's
//!   rect (the DWM-composited desktop captures fine). The caller must activate
//!   the tab first.
//! - **macOS / Linux**: not yet supported — returns an error the UI surfaces.
//!
//! The result is written to a temp PNG file and its path returned; the frontend
//! renders it via Tauri's asset protocol (convertFileSrc).
//!
//! The capture is CROPPED to the webview's effective rect (the content area —
//! or the letterboxed viewport when `resize_viewport` is active): the window
//! client area also contains the sidebar/address-bar chrome, which must not
//! appear in the image — the vision model grounds element coordinates against
//! this screenshot.
//!
//! Visual grounding: callers pass `ElementAnno` boxes (viewport CSS px) and the
//! cropped bitmap gets numbered frames drawn over each element (bright-green
//! border + badge with the element's id), so a vision model can match the
//! numbers it sees against the `id`s in the element list. Everything is scaled
//! by the window's DPI so physical pixels ↔ CSS px stay aligned.

use tauri::{AppHandle, Manager, State};

use crate::webview_manager::{ContentRect, WebviewManager};

/// One element box to overlay on the screenshot, in viewport CSS px.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ElementAnno {
    pub id: u32,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Maximum number of numbered boxes drawn per screenshot (keeps the image
/// readable on dense pages).
const MAX_ANNOS: usize = 40;

/// Extract viewport-visible element boxes from a `get_state()` JSON string
/// (its `elements` array with id/vx/vy/width/height). Off-viewport boxes are
/// dropped — the screenshot only shows the viewport.
pub(crate) fn annotations_from_state(state_json: &str) -> Vec<ElementAnno> {
    let mut out = Vec::new();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(state_json) else {
        return out;
    };
    let Some(elems) = v.get("elements").and_then(|e| e.as_array()) else {
        return out;
    };
    for el in elems {
        let Some(id) = el
            .get("id")
            .and_then(|x| x.as_str())
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let (Some(vx), Some(vy)) = (
            el.get("vx").and_then(|x| x.as_f64()),
            el.get("vy").and_then(|x| x.as_f64()),
        ) else {
            continue;
        };
        let w = el.get("width").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let h = el.get("height").and_then(|x| x.as_f64()).unwrap_or(0.0);
        if vx < -0.5 || vy < -0.5 || w <= 0.0 || h <= 0.0 {
            continue;
        }
        out.push(ElementAnno {
            id,
            x: vx,
            y: vy,
            w,
            h,
        });
        if out.len() >= MAX_ANNOS {
            break;
        }
    }
    out
}

/// Identity and geometry a capture must still match right up to (and after)
/// pixel acquisition. Every entry point — LLM tools, vision chat, scripts and
/// MCP — flows through the capture helpers below, so the post-check lives in
/// ONE place instead of relying on callers remembering a pre-check before a
/// long DOM `await`.
#[derive(Debug, Clone)]
struct CaptureExpectation {
    app: AppHandle,
    tab_id: String,
    rect: ContentRect,
}

fn rect_matches(a: &ContentRect, b: &ContentRect) -> bool {
    const EPS: f64 = 0.5;
    (a.x - b.x).abs() <= EPS
        && (a.y - b.y).abs() <= EPS
        && (a.width - b.width).abs() <= EPS
        && (a.height - b.height).abs() <= EPS
}

fn verify_capture_expected(expected: &CaptureExpectation) -> Result<(), String> {
    let state = expected
        .app
        .try_state::<WebviewManager>()
        .ok_or_else(|| "webview manager unavailable; screenshot discarded".to_string())?;
    if state.active_id().as_deref() != Some(expected.tab_id.as_str()) {
        return Err("截图期间活动标签已切换，已丢弃该画面（防止把其它标签内容发给模型）".into());
    }
    if let Some(why) = crate::webview_manager::content_hidden_blocker(&state) {
        return Err(format!("截图期间页面内容已被遮挡，已丢弃该画面：{why}"));
    }
    let current = state.webview_rect(&expected.tab_id)?;
    if !rect_matches(&current, &expected.rect) {
        return Err("截图期间视口位置或尺寸已变化，已丢弃该画面".into());
    }
    Ok(())
}

fn capture_expectation(
    webview: &tauri::Webview,
    rect: &ContentRect,
) -> Result<CaptureExpectation, String> {
    let tab_id = webview
        .label()
        .strip_prefix("tab-")
        .ok_or_else(|| "截图目标不是浏览器标签 WebView".to_string())?
        .to_string();
    let app = webview.app_handle().clone();
    let expected = CaptureExpectation {
        app,
        tab_id,
        rect: *rect,
    };
    verify_capture_expected(&expected)?;
    Ok(expected)
}

#[cfg(windows)]
async fn target_webview_hwnd(webview: &tauri::Webview) -> Option<usize> {
    let (tx, rx) = tokio::sync::oneshot::channel::<usize>();
    webview
        .with_webview(move |platform| {
            // ICoreWebView2Controller::ParentWindow returns wry's WebView2
            // container HWND for this tab (distinct from the chrome WebView).
            // Pass its address as usize so it is Send across spawn_blocking.
            let controller = platform.controller();
            let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
            if unsafe { controller.ParentWindow(&mut raw as *mut *mut core::ffi::c_void as *mut _) }
                .is_ok()
                && !raw.is_null()
            {
                let _ = tx.send(raw as usize);
            }
        })
        .ok()?;
    tokio::time::timeout(std::time::Duration::from_secs(1), rx)
        .await
        .ok()?
        .ok()
}

#[cfg(not(windows))]
async fn target_webview_hwnd(_webview: &tauri::Webview) -> Option<usize> {
    None
}

#[tauri::command]
pub async fn screenshot_tab(
    _app: AppHandle,
    state: State<'_, WebviewManager>,
    tab_id: String,
) -> Result<String, String> {
    // PrintWindow captures the MAIN window and crops to the content rect. A
    // background tab's webview is parked off-screen, so capturing "it" would
    // return the ACTIVE tab's pixels under the background tab's label —
    // evidence images for the security/test scenes would silently be of the
    // wrong page. Only the active tab is reliably capturable.
    if state.active_id().as_deref() != Some(tab_id.as_str()) {
        return Err("只能截取当前活动标签页的画面（后台标签页无法可靠捕获）".into());
    }
    // A chrome modal overlay (settings / library / about) parks EVERY tab
    // webview off-screen and paints itself over the content rect in the MAIN
    // webview, so PrintWindow would capture the dialog — the settings page
    // shows the MCP token in plaintext — and hand it to whoever asked for the
    // screenshot. Real input already refuses in this state.
    if let Some(why) = crate::webview_manager::content_hidden_blocker(&state) {
        return Err(why);
    }
    let webview = state.tab_webview(&tab_id)?;
    // Crop to the tab's effective webview rect (content rect, or the
    // letterboxed viewport when resize_viewport is active).
    let rect = state
        .webview_rect(&tab_id)
        .unwrap_or_else(|_| state.content_rect());
    capture(&webview, &rect, &[]).await
}

/// The active tab's page as a still: where the file is and the on-screen rect
/// it was cropped to (logical px of the window's client area).
#[derive(Debug, Clone, serde::Serialize)]
pub struct PageFrame {
    pub path: String,
    pub rect: ContentRect,
}

/// The active page as a STILL IMAGE, for the chrome to hold up where the page
/// was while one of its menus hangs into the content area.
///
/// The tab webviews are native windows ABOVE the chrome, so a menu drawn by
/// the chrome over the page was simply covered by it — a tab's right-click
/// menu lost everything below the toolbar. The chrome now takes this still,
/// parks the webview (which is what makes the menu reachable) and shows the
/// still in its place: the page looks unchanged, it just does not move until
/// the menu closes (see `ContextMenu.vue`).
///
/// Deliberately unlike [`screenshot_tab`]:
///
/// - an UNCOMPRESSED bitmap — a context menu cannot wait for a PNG encode,
///   and the file is deleted again by [`discard_page_frame`];
/// - never forces the window to the foreground: when PrintWindow comes back
///   black (routine in a remote session) the screen is grabbed instead, and a
///   capture that fails both ways is simply "no still" (`None`) — the menu
///   then behaves as it did before;
#[tauri::command]
pub async fn capture_page_frame(
    _app: AppHandle,
    state: State<'_, WebviewManager>,
) -> Result<Option<PageFrame>, String> {
    let Some(tab_id) = state.active_id() else {
        return Ok(None);
    };
    // While an overlay hides the content there is no page on screen to still.
    if state.content_hidden() {
        return Ok(None);
    }
    let webview = state.tab_webview(&tab_id).map_err(|e| e.to_string())?;
    let rect = state.webview_rect(&tab_id).map_err(|e| e.to_string())?;
    let expected = capture_expectation(&webview, &rect)?;
    let target_hwnd = target_webview_hwnd(&webview).await;
    let window = webview.window();
    let dpr = window.scale_factor().unwrap_or(1.0);
    // PrintWindow + the file write are blocking work — off the async workers
    // (same pattern as `capture`).
    tauri::async_runtime::spawn_blocking(move || {
        still_window(&window, &rect, dpr, target_hwnd, &expected)
    })
    .await
    .map_err(|e| format!("截图任务失败: {}", e))?
}

/// Delete a still taken by [`capture_page_frame`]. The chrome calls it when
/// the menu that needed the still closes. Only files this module wrote are
/// touched — anything else named here is left alone.
#[tauri::command]
pub async fn discard_page_frame(path: String) -> Result<(), String> {
    let still = std::path::Path::new(&path);
    let name = still.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let ours = still.parent() == Some(std::env::temp_dir().as_path())
        && name.starts_with("xbr-frame-")
        && name.ends_with(".bmp");
    if ours {
        let _ = std::fs::remove_file(still);
    }
    Ok(())
}

pub(crate) async fn capture(
    webview: &tauri::Webview,
    rect: &ContentRect,
    annos: &[ElementAnno],
) -> Result<String, String> {
    let expected = capture_expectation(webview, rect)?;
    // The active tab's webview fills the content area of the main window, so we
    // capture the webview's window. We resolve its HWND via the Tauri Window
    // (stable API) rather than the version-coupled WebView2 controller.
    let window = webview.window();
    let dpr = window.scale_factor().unwrap_or(1.0);
    let anno_dpr = page_render_dpr(webview, dpr).await;
    verify_capture_expected(&expected)?;
    let rect = *rect;
    let annos = annos.to_vec();
    // PrintWindow + GDI+ + PNG encoding are synchronous heavy work; agent
    // loops capture every vision round, so running it inline on the tokio
    // worker stalls the runtime for the whole app. Offload to a blocking
    // thread (same pattern as type_text/upload_file).
    let expected_for_task = expected.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        capture_window(&window, &rect, &annos, dpr, anno_dpr, &expected_for_task)
    })
    .await
    .map_err(|e| format!("截图任务失败: {}", e))??;
    verify_capture_expected(&expected)?;
    Ok(result)
}

/// The DPR page content actually renders at: window scale factor × page zoom.
/// Element boxes are page CSS px, which the compositor rasterizes at
/// scale_factor × devicePixelRatio-in-zoom — at zoom ≠ 1 annotating with the
/// plain scale factor made every numbered frame drift/scale away from its
/// element. Falls back to the window scale factor when the eval fails.
async fn page_render_dpr(webview: &tauri::Webview, fallback: f64) -> f64 {
    // Read the native WebView2 ZoomFactor mirrored by the ledger instead of
    // evaluating page-writable `window.devicePixelRatio`. Avoiding an extra eval
    // also shortens the check-to-capture window.
    if let Some(state) = webview.app_handle().try_state::<WebviewManager>() {
        if let Some(tab_id) = webview.label().strip_prefix("tab-") {
            if let Some(t) = state.list_info().into_iter().find(|t| t.id == tab_id) {
                if t.zoom.is_finite() && t.zoom > 0.0 {
                    return (fallback * t.zoom).clamp(0.25, 16.0);
                }
            }
        }
    }
    fallback
}

/// Capture the webview's window and return raw PNG bytes (for feeding to a
/// multimodal model as base64). Used by the agent's screenshot tool.
pub(crate) async fn capture_bytes(
    webview: &tauri::Webview,
    rect: &ContentRect,
    annos: &[ElementAnno],
) -> Result<Vec<u8>, String> {
    let expected = capture_expectation(webview, rect)?;
    let window = webview.window();
    let dpr = window.scale_factor().unwrap_or(1.0);
    let anno_dpr = page_render_dpr(webview, dpr).await;
    let target_hwnd = target_webview_hwnd(webview).await;
    verify_capture_expected(&expected)?;
    let rect = *rect;
    let annos = annos.to_vec();
    let expected_for_task = expected.clone();
    let bytes = tauri::async_runtime::spawn_blocking(move || {
        capture_window_bytes(
            &window,
            &rect,
            &annos,
            dpr,
            anno_dpr,
            target_hwnd,
            &expected_for_task,
        )
    })
    .await
    .map_err(|e| format!("截图任务失败: {}", e))??;
    // Final gate before the PNG bytes can be attached to an LLM message.
    verify_capture_expected(&expected)?;
    Ok(bytes)
}

/// Capture ONCE and hand back both the PNG bytes (for the model) and a saved
/// temp-file path (for the frontend evidence display / job record). The old
/// pattern of calling `capture` + `capture_bytes` ran the whole
/// PrintWindow→crop→encode pipeline twice per screenshot, and the two images
/// could differ (the second was taken later).
pub(crate) async fn capture_bytes_and_save(
    webview: &tauri::Webview,
    rect: &ContentRect,
    annos: &[ElementAnno],
) -> Result<(Vec<u8>, Option<String>), String> {
    let bytes = capture_bytes(webview, rect, annos).await?;
    // capture_bytes verified immediately before returning; re-check before
    // persisting evidence on disk, and delete the file if state moved under us.
    let expected = capture_expectation(webview, rect)?;
    let path = std::env::temp_dir().join(format!("xbr-shot-{}.png", uuid::Uuid::new_v4()));
    cleanup_stale_shots();
    match write_png_bytes(&path, &bytes) {
        Ok(()) => match verify_capture_expected(&expected) {
            Ok(()) => Ok((bytes, Some(path.to_string_lossy().into_owned()))),
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                Err(e)
            }
        },
        Err(e) => {
            // The model still gets its image; only the evidence file is lost.
            log::warn!("failed to save screenshot evidence file: {}", e);
            Ok((bytes, None))
        }
    }
}

/// Crop the BGRA bottom-up pixel buffer to the content rect (logical px,
/// scaled by `dpr` into physical pixels — the buffer is device pixels).
/// Returns (cw, ch, cropped) clamped to bounds, cropped rows still bottom-up.
///
/// `rect.y` is measured from the TOP of the window (the viewport space the
/// chrome reports), while the buffer's row 0 is the BOTTOM of the window: the
/// crop's top-down rows `cy .. cy + ch` live in the buffer at
/// `h - cy - ch .. h - cy`. Slicing `cy .. cy + ch` straight off the buffer
/// start instead took a band counted from the window's bottom — with a content
/// area that reaches the window's bottom, that band was the window's TOP:
/// chrome plus the top of the page, which the page still then showed as a
/// second browser header above the content.
fn crop_bgra(bits: &[u8], w: u32, h: u32, rect: &ContentRect, dpr: f64) -> (u32, u32, Vec<u8>) {
    // Clamp the offsets first: a rect measured before the window shrank (or
    // before a DPI change) can sit outside the captured client area, and
    // `h - cy - ch` below would underflow — a panic in debug, a wild index in
    // release. With cy == h / cx == w the crop is simply empty.
    let cx = ((rect.x * dpr).max(0.0) as u32).min(w);
    let cy = ((rect.y * dpr).max(0.0) as u32).min(h);
    let cw = (rect.width.max(1.0) * dpr) as u32;
    let ch = (rect.height.max(1.0) * dpr) as u32;
    let cw = cw.min(w.saturating_sub(cx));
    let ch = ch.min(h.saturating_sub(cy));
    let row_size = (w as usize * 4 + 3) & !3;
    let mut out = vec![0u8; cw as usize * ch as usize * 4];
    // The cropped buffer stays bottom-up: its rows are one contiguous slice
    // of the source. The crop's bottom (top-down row cy + ch - 1) sits at
    // source row `h - cy - ch`; its top (top-down row cy) at `h - cy - 1`.
    // Taking `cy .. cy + ch` off the start counted from the window's bottom
    // instead, which put the chrome at the top of the still.
    let src_start = h as usize - cy as usize - ch as usize;
    for y in 0..ch as usize {
        let src = (src_start + y) * row_size + cx as usize * 4;
        let dst = y * cw as usize * 4;
        out[dst..dst + cw as usize * 4].copy_from_slice(&bits[src..src + cw as usize * 4]);
    }
    (cw, ch, out)
}

/// Where the client area sits in a picture of the WHOLE window (physical px).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClientArea {
    /// The size of that picture.
    window_w: i32,
    window_h: i32,
    /// The client area's top-left corner inside it …
    x: i32,
    y: i32,
    /// … and the client area's own size.
    w: i32,
    h: i32,
}

/// `PrintWindow` draws the WHOLE window at (0,0) of the DC — its rectangle,
/// which for a chromeless window includes the invisible frame Windows keeps
/// around it (measured on this app's window: 8px on the left, the right and
/// below; none above). The chrome measures in CLIENT coordinates, and the
/// crop pipeline expects the client area to begin at the picture's origin:
/// inside the picture it begins at `client origin − window origin`. Read as
/// if it began at the picture's, that frame was the left edge of every still
/// and screenshot — a black band down the page, 8px of the page cut off on
/// the right — and a one-row shift more on Windows 11, whose frame has a top.
///
/// `window` is the window rectangle and `client_origin` the client area's
/// origin, both in screen pixels; `client_size` the client area's size. The
/// picture is never read outside itself (a rect measured while the window
/// changed under it).
fn client_in_window(
    window: [i32; 4],
    client_origin: [i32; 2],
    client_size: [i32; 2],
) -> ClientArea {
    let [left, top, right, bottom] = window;
    let (window_w, window_h) = ((right - left).max(1), (bottom - top).max(1));
    let (w, h) = (
        client_size[0].clamp(1, window_w),
        client_size[1].clamp(1, window_h),
    );
    ClientArea {
        x: (client_origin[0] - left).clamp(0, window_w - w),
        y: (client_origin[1] - top).clamp(0, window_h - h),
        w,
        h,
        window_w,
        window_h,
    }
}

// --- annotation drawing (numbered element frames) ---------------------------

// 5x7 bitmap digits for the badge numbers (one u8 per column, low 5 bits).
const FONT_5X7: [[u8; 5]; 10] = [
    [0x0E, 0x11, 0x13, 0x15, 0x0E], // 0
    [0x04, 0x0C, 0x04, 0x04, 0x0E], // 1
    [0x0E, 0x01, 0x0E, 0x10, 0x1F], // 2
    [0x1E, 0x01, 0x0E, 0x01, 0x1E], // 3
    [0x02, 0x06, 0x0A, 0x1F, 0x02], // 4
    [0x1F, 0x10, 0x1E, 0x01, 0x1E], // 5
    [0x0E, 0x10, 0x1E, 0x11, 0x0E], // 6
    [0x1F, 0x01, 0x02, 0x04, 0x04], // 7
    [0x0E, 0x11, 0x0E, 0x11, 0x0E], // 8
    [0x0E, 0x11, 0x0F, 0x01, 0x0E], // 9
];

/// Set one pixel (BGRA) on a bottom-up buffer, clamping to bounds.
#[allow(clippy::too_many_arguments)] // internal loop interface — a param struct would just mirror these 1:1
fn set_px(buf: &mut [u8], row_size: usize, w: u32, h: u32, x: i32, y: i32, b: u8, g: u8, r: u8) {
    if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
        return;
    }
    let idx = (h as usize - 1 - y as usize) * row_size + x as usize * 4;
    buf[idx] = b;
    buf[idx + 1] = g;
    buf[idx + 2] = r;
    buf[idx + 3] = 255;
}

/// Draw one 5x7 digit scaled by `scale` (white) at (x0, y0).
#[allow(clippy::too_many_arguments)] // internal loop interface — a param struct would just mirror these 1:1
fn draw_digit(
    buf: &mut [u8],
    row_size: usize,
    w: u32,
    h: u32,
    x0: i32,
    y0: i32,
    d: usize,
    scale: i32,
) {
    for (col, bits) in FONT_5X7[d].iter().enumerate() {
        let bits = *bits;
        for row in 0..7usize {
            if bits & (1 << row) == 0 {
                continue;
            }
            for sy in 0..scale {
                for sx in 0..scale {
                    set_px(
                        buf,
                        row_size,
                        w,
                        h,
                        x0 + col as i32 * scale + sx,
                        y0 + row as i32 * scale + sy,
                        255,
                        255,
                        255,
                    );
                }
            }
        }
    }
}

/// Draw numbered element frames onto a cropped bottom-up BGRA buffer.
/// Coordinates are viewport CSS px × dpr = physical px (same space as the
/// cropped buffer, whose origin is the viewport's top-left).
fn draw_annotations(buf: &mut [u8], w: u32, h: u32, annos: &[ElementAnno], dpr: f64) {
    let row_size = (w as usize * 4 + 3) & !3;
    let scale = (dpr.round().max(1.0) as i32).min(3);
    // Bright green frame (#00E676) + dark badge (#212134) with a white number.
    let (fr, fg, fb) = (0u8, 230u8, 118u8);
    let (br, bg, bb) = (33u8, 33u8, 52u8);
    for a in annos {
        // The box comes from the page's own getState(), so its coordinates are
        // untrusted: `vx: 1e9, width: 1e9` made the loops below spin ~2×10⁹
        // iterations per annotation (set_px returns early out of bounds, so it
        // was "only" a CPU stall — inside the capture thread). Clamp to the
        // buffer before iterating; anything outside is clipped, not drawn.
        let x = (a.x * dpr).round().clamp(0.0, w as f64) as i32;
        let y = (a.y * dpr).round().clamp(0.0, h as f64) as i32;
        let xw = ((a.x + a.w) * dpr).round().clamp(0.0, w as f64) as i32;
        let yh = ((a.y + a.h) * dpr).round().clamp(0.0, h as f64) as i32;
        if xw <= x || yh <= y {
            continue;
        }
        // 2px frame around the element box.
        for b in 0..2 {
            for px in x..xw {
                set_px(buf, row_size, w, h, px, y + b, fb, fg, fr);
                set_px(buf, row_size, w, h, px, yh - 1 - b, fb, fg, fr);
            }
            for py in y..yh {
                set_px(buf, row_size, w, h, x + b, py, fb, fg, fr);
                set_px(buf, row_size, w, h, xw - 1 - b, py, fb, fg, fr);
            }
        }
        // Badge background (top-left corner; wide enough for 3 digits).
        let bw = (20 * scale).min(xw - x);
        let bh = (10 * scale).min(yh - y);
        for py in y..y + bh {
            for px in x..x + bw {
                set_px(buf, row_size, w, h, px, py, bb, bg, br);
            }
        }
        // The element's id number.
        let mut dx = x + scale;
        for ch in a.id.to_string().chars() {
            let d = ch.to_digit(10).unwrap_or(0) as usize;
            draw_digit(buf, row_size, w, h, dx, y + scale, d, scale);
            dx += 6 * scale;
        }
    }
}

#[cfg(windows)]
fn capture_window(
    window: &tauri::Window,
    rect: &ContentRect,
    annos: &[ElementAnno],
    dpr: f64,
    anno_dpr: f64,
    expected: &CaptureExpectation,
) -> Result<String, String> {
    use windows_sys::Win32::Foundation::HWND;
    verify_capture_expected(expected)?;
    let hwnd = window.hwnd().map_err(|e| e.to_string())?;
    let verify = || verify_capture_expected(expected);
    let (w, h, bits) = window_pixels(hwnd.0 as HWND, None, rect, dpr, &verify)?;
    verify_capture_expected(expected)?;
    let (cw, ch, mut cropped) = crop_bgra(&bits, w, h, rect, dpr);
    draw_annotations(&mut cropped, cw, ch, annos, anno_dpr);
    verify_capture_expected(expected)?;
    let path = std::env::temp_dir().join(format!("xbr-shot-{}.png", uuid::Uuid::new_v4()));
    cleanup_stale_shots();
    write_png(&path, cw, ch, &cropped)?;
    if let Err(e) = verify_capture_expected(expected) {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(path.to_string_lossy().into_owned())
}

/// Delete the temp images this module writes (`xbr-shot-*.png` evidence,
/// `xbr-frame-*.bmp` menu stills) once they are over 24h old. Cheap (only
/// runs right before a new screenshot is written) and keeps long-running
/// test/security/agent sessions from accumulating gigabytes of evidence PNGs
/// — and catches the odd still whose menu closed before it could be deleted.
fn cleanup_stale_shots() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(24 * 3600);
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ours = (name.starts_with("xbr-shot-") && name.ends_with(".png"))
            || (name.starts_with("xbr-frame-") && name.ends_with(".bmp"));
        if !ours {
            continue;
        }
        if let Ok(meta) = e.metadata() {
            if let Ok(modified) = meta.modified() {
                if modified < cutoff {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

#[cfg(not(windows))]
fn capture_window(
    _window: &tauri::Window,
    _rect: &ContentRect,
    _annos: &[ElementAnno],
    _dpr: f64,
    _anno_dpr: f64,
    _expected: &CaptureExpectation,
) -> Result<String, String> {
    Err("screenshots are only supported on Windows in this build".into())
}

#[cfg(windows)]
fn capture_window_bytes(
    window: &tauri::Window,
    rect: &ContentRect,
    annos: &[ElementAnno],
    dpr: f64,
    anno_dpr: f64,
    target_hwnd: Option<usize>,
    expected: &CaptureExpectation,
) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Foundation::HWND;
    verify_capture_expected(expected)?;
    let hwnd = window.hwnd().map_err(|e| e.to_string())?;
    let target_hwnd = target_hwnd.map(|h| h as *mut core::ffi::c_void as HWND);
    let verify = || verify_capture_expected(expected);
    let (w, h, bits) = window_pixels(hwnd.0 as HWND, target_hwnd, rect, dpr, &verify)?;
    verify_capture_expected(expected)?;
    let (cw, ch, mut cropped) = crop_bgra(&bits, w, h, rect, dpr);
    draw_annotations(&mut cropped, cw, ch, annos, anno_dpr);
    let png = encode_png_bytes(cw, ch, &cropped)?;
    verify_capture_expected(expected)?;
    Ok(png)
}

#[cfg(not(windows))]
fn capture_window_bytes(
    _window: &tauri::Window,
    _rect: &ContentRect,
    _annos: &[ElementAnno],
    _dpr: f64,
    _anno_dpr: f64,
    _target_hwnd: Option<usize>,
    _expected: &CaptureExpectation,
) -> Result<Vec<u8>, String> {
    Err("screenshots are only supported on Windows in this build".into())
}

/// The still behind [`capture_page_frame`]: the client area as PrintWindow
/// gives it, cropped to the webview's rect, written as a bitmap.
#[cfg(windows)]
fn still_window(
    window: &tauri::Window,
    rect: &ContentRect,
    dpr: f64,
    target_hwnd: Option<usize>,
    expected: &CaptureExpectation,
) -> Result<Option<PageFrame>, String> {
    use windows_sys::Win32::Foundation::HWND;
    if verify_capture_expected(expected).is_err() {
        return Ok(None);
    }
    let hwnd = window.hwnd().map_err(|e| e.to_string())?;
    let printed = printwindow_pixels(hwnd.0 as HWND).ok();
    let black = |w: u32, h: u32, bits: &[u8]| non_black_ratio(bits, w, h) < 0.005;
    let usable = printed
        .as_ref()
        .is_some_and(|(w, h, bits)| !black(*w, *h, bits));
    let target_hwnd = target_hwnd.map(|h| h as *mut core::ffi::c_void as HWND);
    let verify = || verify_capture_expected(expected);
    let captured = if usable {
        printed
    } else {
        screen_pixels(hwnd.0 as HWND, target_hwnd, rect, dpr, &verify)
    };
    if verify_capture_expected(expected).is_err() {
        return Ok(None);
    }
    // Neither way: a still of a black page is worse than no still.
    let Some((w, h, bits)) = captured else {
        return Ok(None);
    };
    let (cw, ch, cropped) = crop_bgra(&bits, w, h, rect, dpr);
    // A rect outside the captured area (stale after a resize/DPI change)
    // crops to nothing: a zero-size BMP is not a still — let the caller fall
    // back instead of writing an image that cannot decode.
    if cw == 0 || ch == 0 {
        return Ok(None);
    }
    let path =
        std::env::temp_dir().join(format!("xbr-frame-{}.bmp", uuid::Uuid::new_v4().simple()));
    std::fs::write(&path, bmp_bytes(cw, ch, &cropped)).map_err(|e| e.to_string())?;
    Ok(Some(PageFrame {
        path: path.to_string_lossy().into_owned(),
        rect: *rect,
    }))
}

/// Stills are a Windows feature in this build (PrintWindow).
#[cfg(not(windows))]
fn still_window(
    _window: &tauri::Window,
    _rect: &ContentRect,
    _dpr: f64,
    _target_hwnd: Option<usize>,
    _expected: &CaptureExpectation,
) -> Result<Option<PageFrame>, String> {
    Ok(None)
}

/// A 24-bit BMP from a tightly packed bottom-up BGRA buffer. Uncompressed on
/// purpose — see `capture_page_frame`.
fn bmp_bytes(w: u32, h: u32, bgra_bottom_up: &[u8]) -> Vec<u8> {
    const HEAD: usize = 14 + 40;
    let row = ((w as usize) * 3 + 3) & !3;
    let bytes = row * h as usize;
    let mut out = vec![0u8; HEAD + bytes];
    out[0] = b'B';
    out[1] = b'M';
    out[2..6].copy_from_slice(&((HEAD + bytes) as u32).to_le_bytes()); // file size
    out[10..14].copy_from_slice(&(HEAD as u32).to_le_bytes()); // where the pixels start
    out[14..18].copy_from_slice(&40u32.to_le_bytes()); // info header size
    out[18..22].copy_from_slice(&(w as i32).to_le_bytes());
    out[22..26].copy_from_slice(&(h as i32).to_le_bytes()); // positive: bottom-up
    out[26..28].copy_from_slice(&1u16.to_le_bytes()); // planes
    out[28..30].copy_from_slice(&24u16.to_le_bytes()); // bits per pixel
    out[34..38].copy_from_slice(&(bytes as u32).to_le_bytes()); // image size
    for y in 0..h as usize {
        let src = y * w as usize * 4;
        let dst = HEAD + y * row;
        for x in 0..w as usize {
            out[dst + x * 3..dst + x * 3 + 3]
                .copy_from_slice(&bgra_bottom_up[src + x * 4..src + x * 4 + 3]);
        }
    }
    out
}

/// Client-area pixels for the window, preferring `PrintWindow` (captures
/// correctly even when the window is occluded) and falling back to a screen
/// grab when PrintWindow returns a near-black buffer — WebView2's compositor
/// surface doesn't render into GDI DCs in RDP/remote sessions, but the
/// DWM-composited desktop still captures fine.
#[cfg(windows)]
fn window_pixels(
    hwnd: windows_sys::Win32::Foundation::HWND,
    target_hwnd: Option<windows_sys::Win32::Foundation::HWND>,
    rect: &ContentRect,
    dpr: f64,
    verify: &dyn Fn() -> Result<(), String>,
) -> Result<(u32, u32, Vec<u8>), String> {
    let _dpi = DpiContextGuard::per_monitor_v2();
    verify()?;
    // First try WITHOUT touching window state: PrintWindow captures the
    // client area even while occluded, and we must not steal focus from
    // whatever the user is doing just because an agent asked for a screenshot.
    // WebView2's accelerated surface only renders into a GDI DC while the
    // window is visible AND active, though — an inactive/occluded window
    // commonly yields a black buffer in RDP/remote sessions.
    //
    // The blackness gate is 0.5%, not the old 3%: dark-theme pages, video
    // players and terminals easily sit under 3% lit pixels, and every such
    // capture used to trigger force_foreground — a global ALT keypress plus
    // z-order flashing injected into the USER's foreground app once per
    // round. Only a truly all-black buffer is treated as a capture failure,
    // and only when the window doesn't already hold the foreground.
    let (w, h, bits) = printwindow_pixels(hwnd)?;
    if non_black_ratio(&bits, w, h) < 0.005 {
        let fg = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        if fg != hwnd {
            force_foreground(hwnd);
            verify()?;
            let (w, h, bits) = printwindow_pixels(hwnd)?;
            verify()?;
            if non_black_ratio(&bits, w, h) >= 0.005 {
                log::warn!("PrintWindow capture was black until the window was foregrounded");
                return Ok((w, h, bits));
            }
        }
        if let Some(screen) = screen_pixels(hwnd, target_hwnd, rect, dpr, verify) {
            // Screen grab succeeded: only accept it if IT is not near-black
            // (occluded/minimized/black desktop fallback must not poison the
            // model context or write evidence files, R-048).
            if is_near_black_capture(non_black_ratio(&screen.2, screen.0, screen.1)) {
                return Err(
                    "截图捕获近黑/失败：PrintWindow 与屏幕抓取均只返回近黑画面，已拒绝输出黑图；请改用文本观察（get_state）"
                        .to_string(),
                );
            }
            log::warn!("PrintWindow capture came back black — using screen grab instead");
            return Ok(screen);
        }
    }
    // Fallbacks all failed: the `bits` we would return here are still the
    // original near-black PrintWindow buffer — never send that to a model or
    // write it as evidence (R-048). Non-near-black normal buffers unchanged.
    if is_near_black_capture(non_black_ratio(&bits, w, h)) {
        return Err(
            "截图捕获近黑/失败：PrintWindow 重试与屏幕抓取均未得到有效画面，已拒绝输出黑图；请改用文本观察（get_state）"
                .to_string(),
        );
    }
    verify()?;
    Ok((w, h, bits))
}

/// Bring the window to the top of the z-order and activate it — a LAST RESORT
/// used only when `PrintWindow` returned black (see `window_pixels`), since
/// it steals foreground focus from the user. A background process cannot take
/// the foreground on its own, so we force the z-order with `HWND_TOPMOST` and
/// claim foreground rights with a fake ALT keypress, then wait for the
/// compositor to settle before retrying the capture.
#[cfg(windows)]
fn force_foreground(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYEVENTF_KEYUP, VK_MENU};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetForegroundWindow, SetWindowPos, ShowWindow, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOMOVE,
        SWP_NOSIZE, SWP_SHOWWINDOW, SW_RESTORE,
    };
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        // Push to the top of the z-order (works from a background process,
        // unlike SetForegroundWindow), then drop the TOPMOST flag again.
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        // Fake an ALT press so the OS grants us foreground rights, then
        // activate: WebView2 only repaints/captures while visible + active.
        keybd_event(VK_MENU as u8, 0, 0, 0);
        keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
        let _ = SetForegroundWindow(hwnd);
    }
    std::thread::sleep(std::time::Duration::from_millis(400));
}

/// Capture the window's client area via `PrintWindow` + `PW_RENDERFULLCONTENT`
/// into a GDI+ bitmap's HDC — WITHOUT touching window state or focus (see
/// `window_pixels` for the black-buffer retry chain).
///
/// Why GDI+ instead of a plain `CreateDIBSection` DC? WebView2's WM_PRINT
/// handler refuses to render into a raw GDI memory DC in RDP sessions
/// (PrintWindow returns FALSE and the DIB stays untouched), while the same call
/// into the HDC of a GDI+ 32bpp bitmap renders correctly — empirically verified
/// side-by-side. GDI+ scanlines are top-down, so rows are flipped on copy to
/// keep the shared bottom-up BGRA pipeline unchanged.
///
/// `PrintWindow` draws the whole window, invisible frame and all (see
/// `client_in_window`): the bitmap is sized to that, and only the client area
/// is read out of it.
/// Returns (w, h, BGRA bottom-up) of the CLIENT area.
#[cfg(windows)]
fn printwindow_pixels(
    hwnd: windows_sys::Win32::Foundation::HWND,
) -> Result<(u32, u32, Vec<u8>), String> {
    let _dpi = DpiContextGuard::per_monitor_v2();
    printwindow_pixels_in_current_context(hwnd)
}

#[cfg(windows)]
fn printwindow_pixels_in_current_context(
    hwnd: windows_sys::Win32::Foundation::HWND,
) -> Result<(u32, u32, Vec<u8>), String> {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect};

    // Measured in the thread's own DPI context, like the sizes always were:
    // physical pixels — the pixels of the picture too.
    let mut client = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let mut window = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let mut origin = POINT { x: 0, y: 0 };
    let measured = unsafe {
        let _ = GetClientRect(hwnd, &mut client);
        GetWindowRect(hwnd, &mut window) != 0 && ClientToScreen(hwnd, &mut origin) != 0
    };
    let size = [
        (client.right - client.left).max(1),
        (client.bottom - client.top).max(1),
    ];
    // Not measurable (no such window any more): a picture that is the client
    // area and nothing else — what the capture used to assume anyway.
    let area = if measured {
        client_in_window(
            [window.left, window.top, window.right, window.bottom],
            [origin.x, origin.y],
            size,
        )
    } else {
        ClientArea {
            x: 0,
            y: 0,
            w: size[0],
            h: size[1],
            window_w: size[0],
            window_h: size[1],
        }
    };

    let Some(_token) = gdiplus_token() else {
        return Err("GDI+ failed to initialize".into());
    };

    // Measurement above and PrintWindow below both run in the SAME explicit
    // PerMonitorV2 context (established by the caller's DpiContextGuard), so
    // window/client dimensions, border offsets and bitmap pixels share one
    // physical-pixel coordinate space on 125%/150%/mixed-DPI monitors.
    unsafe { capture_into_gdiplus(hwnd, area) }
}

/// Restores the calling thread's previous DPI awareness context on every exit.
#[cfg(windows)]
struct DpiContextGuard(windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);

#[cfg(windows)]
impl DpiContextGuard {
    fn per_monitor_v2() -> Self {
        // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 == -4 (documented handle value).
        let prev =
            unsafe { windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(-4isize as _) };
        Self(prev)
    }
}

#[cfg(windows)]
impl Drop for DpiContextGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

/// The actual GDI+ PrintWindow capture (kept in its own fn so the DPI-context
/// wrapper above stays obvious): a picture of the whole window, of which only
/// the client area is handed on. Returns (w, h, BGRA bottom-up) of the client area.
#[cfg(windows)]
unsafe fn capture_into_gdiplus(
    hwnd: windows_sys::Win32::Foundation::HWND,
    area: ClientArea,
) -> Result<(u32, u32, Vec<u8>), String> {
    use windows_sys::Win32::Graphics::GdiPlus::{
        BitmapData, GdipBitmapLockBits, GdipBitmapUnlockBits, GdipCreateBitmapFromScan0,
        GdipDeleteGraphics, GdipDisposeImage, GdipGetDC, GdipGetImageGraphicsContext,
        GdipReleaseDC, GpBitmap, GpGraphics, GpImage, ImageLockModeRead, Rect,
    };
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    let (w, h) = (area.w, area.h);
    unsafe {
        let mut bitmap: *mut GpBitmap = std::ptr::null_mut();
        let status = GdipCreateBitmapFromScan0(
            // The WHOLE window: that is what PrintWindow draws, and the
            // client area is picked out of it below.
            area.window_w,
            area.window_h,
            0, // stride 0 → GDI+ picks a 4-byte-aligned stride
            GDI_PLUS_PF_32BPP_ARGB,
            std::ptr::null(),
            &mut bitmap,
        );
        if status != 0 || bitmap.is_null() {
            return Err("GdipCreateBitmapFromScan0 failed".into());
        }
        let mut graphics: *mut GpGraphics = std::ptr::null_mut();
        let status = GdipGetImageGraphicsContext(bitmap as *mut GpImage, &mut graphics);
        if status != 0 || graphics.is_null() {
            let _ = GdipDisposeImage(bitmap as *mut GpImage);
            return Err("GdipGetImageGraphicsContext failed".into());
        }
        let mut hdc: windows_sys::Win32::Graphics::Gdi::HDC = std::ptr::null_mut();
        let status = GdipGetDC(graphics, &mut hdc);
        if status != 0 || hdc.is_null() {
            let _ = GdipDisposeImage(bitmap as *mut GpImage);
            let _ = GdipDeleteGraphics(graphics);
            return Err("GdipGetDC failed".into());
        }

        // PW_RENDERFULLCONTENT (0x2) forces full composition for the
        // hardware-accelerated WebView2 surface (plain BitBlt yields black).
        let _ = PrintWindow(hwnd, hdc, 0x2);
        let _ = GdipReleaseDC(graphics, hdc);

        // Copy the locked scanlines (top-down) into a bottom-up BGRA buffer so
        // the shared crop/annotate/encode pipeline stays unchanged.
        let mut data = BitmapData {
            Width: 0,
            Height: 0,
            Stride: 0,
            PixelFormat: 0,
            Scan0: std::ptr::null_mut(),
            Reserved: 0,
        };
        // Only the client area is locked out of the picture of the whole
        // window: `Scan0` is its first pixel, and `Stride` remains that of the
        // whole bitmap (checked against a plain capture of the same window).
        let status = GdipBitmapLockBits(
            bitmap,
            &Rect {
                X: area.x,
                Y: area.y,
                Width: w,
                Height: h,
            },
            ImageLockModeRead as u32,
            GDI_PLUS_PF_32BPP_ARGB,
            &mut data,
        );
        if status != 0 || data.Scan0.is_null() {
            let _ = GdipDisposeImage(bitmap as *mut GpImage);
            let _ = GdipDeleteGraphics(graphics);
            return Err("GdipBitmapLockBits failed".into());
        }
        let stride = data.Stride as usize;
        let src = data.Scan0 as *const u8;
        let row_size = (w as usize * 4 + 3) & !3;
        let mut bits = vec![0u8; (w as usize * h as usize * 4) + 3];
        for y in 0..h as usize {
            let srow = y * stride;
            let drow = (h as usize - 1 - y) * row_size;
            let row = std::slice::from_raw_parts(src.add(srow), w as usize * 4);
            bits[drow..drow + w as usize * 4].copy_from_slice(row);
        }
        let _ = GdipBitmapUnlockBits(bitmap, &mut data);
        let _ = GdipDisposeImage(bitmap as *mut GpImage);
        let _ = GdipDeleteGraphics(graphics);
        Ok((w as u32, h as u32, bits))
    }
}

/// GDI+ must be initialized once per process before any gdiplus.dll call.
/// The startup token is intentionally never shut down (app-lifetime use).
static GDI_PLUS: std::sync::OnceLock<Result<usize, ()>> = std::sync::OnceLock::new();
fn gdiplus_token() -> Option<usize> {
    use windows_sys::Win32::Graphics::GdiPlus::{GdiplusStartup, GdiplusStartupInput};
    GDI_PLUS
        .get_or_init(|| {
            let input = GdiplusStartupInput {
                GdiplusVersion: 1,
                DebugEventCallback: 0,
                SuppressBackgroundThread: 0,
                SuppressExternalCodecs: 0,
            };
            let mut token: usize = 0;
            // SAFETY: valid pointers, one-time init guarded by OnceLock.
            let status = unsafe { GdiplusStartup(&mut token, &input, std::ptr::null_mut()) };
            if status == 0 {
                // GdiplusStartup's Status::Ok == 0
                Ok(token)
            } else {
                Err(())
            }
        })
        .ok()
}

/// GDI+ `PixelFormat32bppARGB` (premultiplied ARGB; BGRA in memory,
/// scanlines top-down). Not exposed as a constant by windows-sys.
const GDI_PLUS_PF_32BPP_ARGB: i32 = 0x0026_200A;

/// BitBlt the window's client rect straight from the screen DC (a live grab of
/// the DWM-composited desktop). Used when PrintWindow returns black — the
/// composited frame buffer captures fine in RDP sessions. Returns None when
/// the window is minimized, off-screen, or the BitBlt fails. The buffer is the
/// full client area (same coordinate space as `printwindow_pixels`), so the
/// shared crop pipeline applies unchanged.
#[cfg(windows)]
fn screen_pixels(
    hwnd: windows_sys::Win32::Foundation::HWND,
    target_hwnd: Option<windows_sys::Win32::Foundation::HWND>,
    rect: &ContentRect,
    dpr: f64,
    verify: &dyn Fn() -> Result<(), String>,
) -> Option<(u32, u32, Vec<u8>)> {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetClientRect, GetForegroundWindow, GetSystemMetrics, GetWindowRect, IsChild,
        IsWindow, WindowFromPoint, GA_ROOT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };

    // Capture a physical rectangle from the desktop ONLY when it is provably
    // showing our target WebView — never another foreground app, never the
    // chrome main WebView that appears where a page was parked.
    unsafe fn area_is_target(
        hwnd: windows_sys::Win32::Foundation::HWND,
        target_hwnd: Option<windows_sys::Win32::Foundation::HWND>,
        screen_box: (i32, i32, i32, i32),
    ) -> bool {
        if GetForegroundWindow() != hwnd {
            return false;
        }
        if target_hwnd.is_some_and(|t| IsWindow(t) == 0) {
            return false;
        }
        let (left, top, right, bottom) = screen_box;
        if right - left < 4 || bottom - top < 4 {
            return false;
        }
        let inset = 2;
        let points = [
            POINT {
                x: left + inset,
                y: top + inset,
            },
            POINT {
                x: right - 1 - inset,
                y: top + inset,
            },
            POINT {
                x: left + inset,
                y: bottom - 1 - inset,
            },
            POINT {
                x: right - 1 - inset,
                y: bottom - 1 - inset,
            },
            POINT {
                x: (left + right) / 2,
                y: (top + bottom) / 2,
            },
        ];
        for pt in points {
            let hit = WindowFromPoint(pt);
            if hit.is_null() {
                return false;
            }
            if let Some(target) = target_hwnd {
                if hit != target && IsChild(target, hit) == 0 {
                    return false;
                }
            } else if GetAncestor(hit, GA_ROOT) != hwnd {
                return false;
            }
            if GetForegroundWindow() != hwnd {
                return false;
            }
        }
        true
    }

    unsafe {
        let _dpi = DpiContextGuard::per_monitor_v2();
        let mut wr = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetWindowRect(hwnd, &mut wr) == 0 {
            return None;
        }
        let win_w = wr.right - wr.left;
        let win_h = wr.bottom - wr.top;
        if win_w <= 0 || win_h <= 0 || wr.left <= -30000 || wr.top <= -30000 {
            return None;
        }
        let mut origin = POINT { x: 0, y: 0 };
        if ClientToScreen(hwnd, &mut origin) == 0 {
            return None;
        }
        let mut cr = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let _ = GetClientRect(hwnd, &mut cr);
        let cw = (cr.right - cr.left).max(1);
        let ch = (cr.bottom - cr.top).max(1);
        let sx = origin.x;
        let sy = origin.y;

        let vsx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vsy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vsw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vsh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        // Only read the region we will actually send to the model (the crop),
        // and verify THAT region's on-screen ownership. Requiring the whole
        // client area to be on one monitor used to reject harmless edge cases,
        // while cropping only later meant corners outside the crop weren't
        // checked. Verify both: the crop is on-screen and belongs to target.
        let cx0 = (rect.x * dpr).max(0.0).round() as i32;
        let cy0 = (rect.y * dpr).max(0.0).round() as i32;
        let crop_w = (rect.width.max(1.0) * dpr).round() as i32;
        let crop_h = (rect.height.max(1.0) * dpr).round() as i32;
        let crop_left = (sx + cx0).max(sx).min(sx + cw);
        let crop_top = (sy + cy0).max(sy).min(sy + ch);
        let crop_right = (sx + cx0 + crop_w).min(sx + cw).min(vsx + vsw);
        let crop_bottom = (sy + cy0 + crop_h).min(sy + ch).min(vsy + vsh);
        if crop_left < vsx
            || crop_top < vsy
            || crop_right - crop_left < 4
            || crop_bottom - crop_top < 4
        {
            return None;
        }
        let _ = verify();

        // Compute grab rectangle for the whole client area (keeps crop_bgra's
        // bottom-up full-client coordinate space intact), but verify all four
        // corners + centre of the CROP region so a popup over part of the page
        // outside the crop cannot poison it, and none of the crop is foreign.
        if sx < vsx || sy < vsy || sx + cw > vsx + vsw || sy + ch > vsy + vsh {
            return None;
        }
        if !area_is_target(
            hwnd,
            target_hwnd,
            (crop_left, crop_top, crop_right, crop_bottom),
        ) {
            return None;
        }
        // Also require target ownership for the full client area when it is
        // captured, because PrintWindow returns full client pixels.
        if !area_is_target(hwnd, target_hwnd, (sx, sy, sx + cw, sy + ch)) {
            return None;
        }

        let screen_dc = GetDC(std::ptr::null_mut());
        if screen_dc.is_null() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_null() {
            let _ = ReleaseDC(std::ptr::null_mut(), screen_dc);
            return None;
        }
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: cw,
                biHeight: ch,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD {
                rgbRed: 0,
                rgbGreen: 0,
                rgbBlue: 0,
                rgbReserved: 0,
            }; 1],
        };
        let mut dib_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(
            screen_dc,
            &bi,
            DIB_RGB_COLORS,
            &mut dib_ptr,
            std::ptr::null_mut(),
            0,
        );
        if bmp.is_null() || dib_ptr.is_null() {
            if !bmp.is_null() {
                let _ = DeleteObject(bmp as _);
            }
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(std::ptr::null_mut(), screen_dc);
            return None;
        }
        let old = SelectObject(mem_dc, bmp as _);
        let ok = BitBlt(mem_dc, 0, 0, cw, ch, screen_dc, sx, sy, SRCCOPY);
        // Re-verify ownership AFTER BitBlt: if the user switched foreground or
        // an overlay covered content during the grab, discard the pixels and
        // never return them (not even as a local file).
        let still_safe = ok != 0
            && verify().is_ok()
            && area_is_target(
                hwnd,
                target_hwnd,
                (crop_left, crop_top, crop_right, crop_bottom),
            )
            && area_is_target(hwnd, target_hwnd, (sx, sy, sx + cw, sy + ch));
        let bits = if still_safe {
            std::slice::from_raw_parts(dib_ptr as *const u8, (cw * ch * 4) as usize).to_vec()
        } else {
            Vec::new()
        };
        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp as _);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(std::ptr::null_mut(), screen_dc);
        if !still_safe {
            return None;
        }
        Some((cw as u32, ch as u32, bits))
    }
}

/// Pure near-black capture gate (R-048): below 0.5% lit pixels is a capture
/// failure, never evidence to hand to the model. Non-black ratios unchanged.
fn is_near_black_capture(ratio: f64) -> bool {
    ratio < 0.005
}

/// Fraction of sampled pixels with luma above 24 (i.e. not near-black).
/// PrintWindow returns an all-black buffer in RDP/remote sessions; a cheap
/// sample over the buffer detects that so we can switch to a screen grab.
#[cfg_attr(not(windows), allow(dead_code))]
fn non_black_ratio(bits: &[u8], w: u32, h: u32) -> f64 {
    if w == 0 || h == 0 {
        return 0.0;
    }
    let row_size = (w as usize * 4 + 3) & !3;
    let step = 7usize; // sample every 7th pixel each direction (~1/49)
    let mut lit = 0usize;
    let mut total = 0usize;
    let mut y = 0usize;
    while y < h as usize {
        let row = (h as usize - 1 - y) * row_size; // bottom-up rows
        let mut x = 0usize;
        while x < w as usize {
            let i = row + x * 4;
            let luma =
                (bits[i] as u32 * 11 + bits[i + 1] as u32 * 59 + bits[i + 2] as u32 * 30) / 100;
            if luma > 24 {
                lit += 1;
            }
            total += 1;
            x += step;
        }
        y += step;
    }
    if total == 0 {
        0.0
    } else {
        lit as f64 / total as f64
    }
}

/// Encode BGRA bottom-up pixels into a PNG byte vector (RGBA, top-down).
fn encode_png_bytes(w: u32, h: u32, bgra_bottom_up: &[u8]) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let wtr = std::io::BufWriter::new(&mut buf);
    let mut enc = png::Encoder::new(wtr, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let rgba = flip_bgra_to_rgba(w, h, bgra_bottom_up);
    writer.write_image_data(&rgba).map_err(|e| e.to_string())?;
    drop(writer);
    Ok(buf)
}

/// Flip bottom-up BGRA rows to top-down RGBA (vertical flip + B/R swap).
fn flip_bgra_to_rgba(w: u32, h: u32, bgra_bottom_up: &[u8]) -> Vec<u8> {
    let row_size = (w as usize * 4 + 3) & !3;
    let mut rgba = vec![0u8; w as usize * h as usize * 4];
    for y in 0..h as usize {
        let src_row = (h as usize - 1 - y) * row_size;
        let dst_row = y * w as usize * 4;
        for x in 0..w as usize {
            let s = src_row + x * 4;
            let d = dst_row + x * 4;
            rgba[d] = bgra_bottom_up[s + 2]; // R
            rgba[d + 1] = bgra_bottom_up[s + 1]; // G
            rgba[d + 2] = bgra_bottom_up[s]; // B
            rgba[d + 3] = 255; // A
        }
    }
    rgba
}

#[cfg(windows)]
fn write_png(
    path: &std::path::Path,
    w: u32,
    h: u32,
    bgra_bottom_up: &[u8],
) -> Result<std::path::PathBuf, String> {
    let bytes = encode_png_bytes(w, h, bgra_bottom_up)?;
    std::fs::write(path, &bytes).map_err(|e| e.to_string())?;
    Ok(path.to_path_buf())
}

/// Write already-encoded PNG bytes to a file (evidence copy of a capture the
/// model is also receiving, so the pixels shown to the user are exactly the
/// pixels the model saw).
fn write_png_bytes(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        bmp_bytes, client_in_window, crop_bgra, is_near_black_capture, non_black_ratio, ClientArea,
    };

    #[test]
    fn near_black_fallback_is_rejected_but_normal_frames_pass() {
        assert!(is_near_black_capture(0.0));
        assert!(is_near_black_capture(0.0049));
        assert!(!is_near_black_capture(0.005));
        assert!(!is_near_black_capture(0.01));
        // Pure pixel sampler: all-zero BGRA buffer has ratio 0; a mostly lit
        // buffer (bright background with a tiny dark icon) is not near-black.
        let (w, h) = (70u32, 70u32);
        let black = vec![0u8; (w as usize * 4) * h as usize];
        assert_eq!(non_black_ratio(&black, w, h), 0.0);
        assert!(is_near_black_capture(non_black_ratio(&black, w, h)));
        let mut light = vec![255u8; (w as usize * 4) * h as usize];
        // Darken 1 out of 100 sampled pixels -> ratio 0.99 (well above 0.005).
        light[0] = 0;
        light[1] = 0;
        light[2] = 0;
        assert!(non_black_ratio(&light, w, h) >= 0.99);
        assert!(!is_near_black_capture(non_black_ratio(&light, w, h)));
    }
    use crate::webview_manager::ContentRect;

    /// `PrintWindow` draws the whole window rect, the invisible frame around a
    /// chromeless window included; the client area sits inside that picture.
    /// (The first set of numbers is the main window's, measured: a 1200×800
    /// client area, the frame 8px wide on the left.)
    #[test]
    fn the_client_area_is_found_inside_a_picture_of_the_whole_window() {
        let area = client_in_window([45, 149, 1261, 957], [53, 149], [1200, 800]);
        assert_eq!(
            area,
            ClientArea {
                x: 8,
                y: 0,
                w: 1200,
                h: 800,
                window_w: 1216,
                window_h: 808
            }
        );
        // Maximized: the window rect hangs over the work area on every side.
        assert_eq!(
            client_in_window([-8, -8, 1928, 1048], [0, 0], [1920, 1040]),
            ClientArea {
                x: 8,
                y: 8,
                w: 1920,
                h: 1040,
                window_w: 1936,
                window_h: 1056
            }
        );
        // No frame at all: the picture IS the client area.
        assert_eq!(
            client_in_window([0, 0, 640, 480], [0, 0], [640, 480]),
            ClientArea {
                x: 0,
                y: 0,
                w: 640,
                h: 480,
                window_w: 640,
                window_h: 480
            }
        );
        // Never read outside the picture — a rect measured while the window
        // changed under it is pulled back in, not indexed past the edge.
        let clamped = client_in_window([0, 0, 100, 100], [10, -20], [80, 60]);
        assert_eq!(
            (clamped.x, clamped.y, clamped.w, clamped.h),
            (10, 0, 80, 60)
        );
        let oversized = client_in_window([0, 0, 100, 100], [90, 0], [120, 60]);
        assert_eq!(
            (oversized.x, oversized.y, oversized.w, oversized.h),
            (0, 0, 100, 60)
        );
        let nothing = client_in_window([0, 0, 0, 0], [0, 0], [0, 0]);
        assert_eq!(
            nothing,
            ClientArea {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
                window_w: 1,
                window_h: 1
            }
        );
    }

    /// The crop rect is in top-down viewport coordinates; the captured buffer
    /// is bottom-up. A crop taken off the start of the buffer instead of its
    /// top-down row took the window's CHROME band — the page still showed a
    /// second browser header above the page.
    #[test]
    fn a_crop_is_taken_from_the_top_of_the_bottom_up_buffer() {
        // 2×6 window; every pixel of top-down row r carries r*10.
        let (w, h) = (2u32, 6u32);
        let row_size = (w as usize * 4 + 3) & !3;
        let mut bits = vec![0u8; row_size * h as usize];
        for top_down_y in 0..h as usize {
            let row = (h as usize - 1 - top_down_y) * row_size;
            for x in 0..w as usize {
                bits[row + x * 4] = (top_down_y * 10) as u8;
            }
        }
        let rect = ContentRect {
            x: 0.0,
            y: 2.0,
            width: 2.0,
            height: 3.0,
        };
        let (cw, ch, out) = crop_bgra(&bits, w, h, &rect, 1.0);
        assert_eq!((cw, ch), (2, 3));
        // The cropped buffer stays bottom-up: its row 0 is the crop's bottom
        // (top-down row 4), then row 3 and row 2. The old, bottom-relative
        // slice gave 30, 20, 10 — a band of the window from the top.
        for (i, expected) in [40u8, 30, 20].iter().enumerate() {
            let row = i * cw as usize * 4;
            assert_eq!(out[row], *expected, "cropped row {i}");
        }
        // A horizontal offset is taken from the left of the buffer as usual.
        let rect = ContentRect {
            x: 1.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        };
        let (cw, _, out) = crop_bgra(&bits, w, h, &rect, 1.0);
        assert_eq!(cw, 1);
        // One row at the TOP of the window is top-down row 0 (value 0).
        assert_eq!(out[0], 0);
        // A stale rect that starts outside the captured area (a resize/DPI
        // change between measurement and capture) is an empty crop, not an
        // underflow in `h - cy - ch` / an out-of-bounds source slice.
        for rect in [
            ContentRect {
                x: 0.0,
                y: 10.0,
                width: 2.0,
                height: 3.0,
            },
            ContentRect {
                x: 10.0,
                y: 0.0,
                width: 2.0,
                height: 3.0,
            },
        ] {
            let (cw, ch, out) = crop_bgra(&bits, w, h, &rect, 1.0);
            assert!(cw == 0 || ch == 0, "{cw}x{ch}");
            assert!(out.is_empty());
        }
    }

    #[test]
    fn a_still_is_a_24_bit_bottom_up_bitmap_with_padded_rows() {
        // 2×2 pixels, bottom-up BGRA: the BOTTOM row (1,2,3) (4,5,6) is
        // stored first, the top row (7,8,9) (10,11,12) after it.
        let bgra: [u8; 16] = [
            1, 2, 3, 255, 4, 5, 6, 255, // bottom row
            7, 8, 9, 255, 10, 11, 12, 255, // top row
        ];
        let bmp = bmp_bytes(2, 2, &bgra);
        // 'BM', the whole file size, and where the pixels start.
        assert_eq!(&bmp[0..2], b"BM");
        // 54 bytes of headers + 2 rows of (2 px × 3 bytes, padded to 4) = 8.
        assert_eq!(&bmp[2..6], &70u32.to_le_bytes());
        assert_eq!(&bmp[10..14], &54u32.to_le_bytes());
        assert_eq!(&bmp[18..22], &2i32.to_le_bytes());
        assert_eq!(&bmp[22..26], &2i32.to_le_bytes());
        assert_eq!(&bmp[28..30], &24u16.to_le_bytes());
        // Rows stay bottom-up and keep their BGR order; each is padded to a
        // multiple of four bytes.
        assert_eq!(
            &bmp[54..],
            &[1, 2, 3, 4, 5, 6, 0, 0, 7, 8, 9, 10, 11, 12, 0, 0]
        );
        // A width that needs no padding leaves none.
        let wide = bmp_bytes(4, 1, &[0; 64]);
        assert_eq!(wide.len(), 54 + 12);
    }
}

#[cfg(test)]
mod capture_guard_tests {
    use super::{rect_matches, ContentRect};

    #[test]
    fn capture_rect_guard_rejects_geometry_drift() {
        let base = ContentRect {
            x: 12.0,
            y: 80.0,
            width: 1000.0,
            height: 700.0,
        };
        assert!(rect_matches(
            &base,
            &ContentRect {
                x: 12.2,
                y: 79.9,
                width: 1000.0,
                height: 700.2
            }
        ));
        assert!(!rect_matches(
            &base,
            &ContentRect {
                x: 0.0,
                y: 80.0,
                width: 1000.0,
                height: 700.0
            }
        ));
        assert!(!rect_matches(
            &base,
            &ContentRect {
                x: 12.0,
                y: 80.0,
                width: 800.0,
                height: 700.0
            }
        ));
    }

    #[cfg(windows)]
    #[test]
    fn dpi_context_guard_restores_previous_context() {
        use windows_sys::Win32::UI::HiDpi::{
            AreDpiAwarenessContextsEqual, GetAwarenessFromDpiAwarenessContext,
            GetThreadDpiAwarenessContext, SetThreadDpiAwarenessContext,
            DPI_AWARENESS_CONTEXT_UNAWARE, DPI_AWARENESS_PER_MONITOR_AWARE,
        };
        unsafe {
            let original = GetThreadDpiAwarenessContext();
            // Put the thread in a known DIFFERENT context (UNAWARE) so the
            // guard's switch and restoration are both observable.
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE);
            let prior_unaware = GetThreadDpiAwarenessContext();
            {
                let _guard = super::DpiContextGuard::per_monitor_v2();
                let current = GetThreadDpiAwarenessContext();
                assert_eq!(
                    GetAwarenessFromDpiAwarenessContext(current),
                    DPI_AWARENESS_PER_MONITOR_AWARE
                );
            }
            let restored = GetThreadDpiAwarenessContext();
            let restored_matches = AreDpiAwarenessContextsEqual(restored, prior_unaware) != 0;
            // Restore the test runner thread's original context BEFORE asserting.
            SetThreadDpiAwarenessContext(original);
            assert!(restored_matches);
        }
    }
}
