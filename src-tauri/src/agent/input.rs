//! Human-like native input (仿人操作模式) — REAL mouse/keyboard simulation.
//!
//! The screenshot mode observes the page (screenshot + element list with page
//! coordinates) but acts through synthetic DOM events. Human-like mode extends
//! that observation with REAL OS-level input via SendInput: the system cursor
//! visibly moves to the target coordinates and clicks, keys are typed on the
//! physical keyboard. This reaches pages/behaviors synthetic events can't
//! (trusted-event handlers, canvas apps, native drag-and-drop, IME text).
//!
//! Coordinate mapping: the element list gives PAGE coordinates (viewport +
//! scroll offset, CSS px). Screen coordinates = webview client origin on screen
//! (ClientToScreen) + (content-rect offset + page − scroll) × devicePixelRatio.
//! The content-rect offset matters: the webview sits inside the window at
//! (rect.x, rect.y) — to the right of the sidebar and below the address bar —
//! so omitting it would systematically misplace every click.

use tauri::Webview;

use crate::webview_manager::{eval_webview, WebviewManager};

#[cfg(windows)]
pub(crate) use windows_impl::*;

#[cfg(not(windows))]
pub(crate) use stubs::*;

// --- humanization engine (phase 2) -------------------------------------------
//
// Behavioral realism for the real-input path: keystroke inter-delays drawn
// from a log-normal-ish distribution, per-action jitter, and curved (Bezier)
// mouse trajectories instead of linear interpolation. Levels:
//   0 off       — deterministic timings (fastest, most detectable)
//   1 fast      — small jitter, no typos
//   2 balanced  — realistic delays + jitter + rare typos (default)
//   3 paranoid  — wide delays, frequent pauses, more typos
// The level is process-global (set via the set_humanize command / agent tool)
// and read by the Windows input primitives below.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

static HUMANIZE_LEVEL: AtomicU8 = AtomicU8::new(2);

/// 0=off, 1=fast, 2=balanced, 3=paranoid.
pub(crate) fn set_humanize_level(level: u8) {
    HUMANIZE_LEVEL.store(level.min(3), Ordering::Relaxed);
}

pub(crate) fn get_humanize_level() -> u8 {
    HUMANIZE_LEVEL.load(Ordering::Relaxed)
}

/// A native-input sequence's PRIVATE abort token. `with_timeout` drops the
/// future but CANNOT stop the spawn_blocking thread; the blocking primitives
/// poll their sequence's flag per keystroke/step so a timed-out `type_text`
/// or drag stops instead of injecting events into whatever window is
/// foreground by then.
///
/// One token per sequence (no process-global flag): an abort from run A's
/// timeout hits exactly run A's sequence — a concurrent sequence from run B
/// is untouched, and no later call can "reset" (and thus resume) an aborted
/// one. The two races the old global `AtomicBool` had are structurally gone.
#[derive(Clone)]
pub(crate) struct InputSeq {
    flag: Arc<AtomicBool>,
}

impl InputSeq {
    pub(crate) fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
        }
    }
    /// Stop this sequence at its next keystroke/step boundary.
    pub(crate) fn abort(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }
    /// Test-facing twin read (production polls go through `input_aborted`).
    #[cfg(test)]
    fn aborted(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
}

impl Default for InputSeq {
    fn default() -> Self {
        Self::new()
    }
}

// The flag of the input sequence CURRENTLY running on this blocking thread.
// Installed by the async wrappers right before the primitive runs, cleared
// after — the primitives themselves stay untouched and keep calling
// `input_aborted`. (Plain comment: doc comments can't attach to a macro.)
thread_local! {
    static CURRENT_SEQ: std::cell::RefCell<Option<Arc<AtomicBool>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` as one abortable input sequence: the tool arm keeps the twin
/// [`InputSeq`] handle and calls `abort()` on timeout; this side installs
/// the flag so the blocking primitive's `input_aborted()` polls resolve.
fn run_with_seq<T>(seq: &InputSeq, f: impl FnOnce() -> T) -> T {
    CURRENT_SEQ.with(|c| *c.borrow_mut() = Some(seq.flag.clone()));
    let r = f();
    CURRENT_SEQ.with(|c| *c.borrow_mut() = None);
    r
}

/// Whether the CURRENT sequence has been aborted. False outside a sequence.
fn input_aborted() -> bool {
    CURRENT_SEQ.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
    })
}

// Xorshift64* RNG — cheap, no external crate. Thread-local so concurrent
// input streams don't share a mutating seed under lock contention.
thread_local! {
    static RNG: std::cell::Cell<u64> = std::cell::Cell::new(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64 ^ 0x9E3779B97F4A7C15)
            .unwrap_or(0xDEADBEEF)
            | 1,
    );
}

fn rand_u64() -> u64 {
    RNG.with(|r| {
        let mut x = r.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        r.set(x);
        x.wrapping_mul(0x2545F4914F6CDD1D)
    })
}

/// Uniform f64 in [0, 1).
fn rand_f64() -> f64 {
    (rand_u64() >> 11) as f64 / (1u64 << 53) as f64
}

fn humanize_active() -> bool {
    get_humanize_level() > 0
}

/// A keystroke inter-delay: base × (0.5..1.8) log-ish distribution — humans
/// hit most keys fast but occasionally pause (bursts and hesitations).
pub(crate) fn human_type_delay(base_ms: u64) -> u64 {
    let level = get_humanize_level();
    if level == 0 {
        return base_ms;
    }
    let spread = match level {
        1 => 0.3,
        3 => 1.6,
        _ => 0.9,
    };
    // -ln(U) gives an exponential-ish long tail; clamp so we never stall.
    let u = rand_f64().max(1e-9);
    let f = 1.0 + spread * (-u.ln() - 0.7);
    (base_ms as f64 * f.clamp(0.4, 3.5)) as u64
}

/// Whether to inject a typo for this character (rare; balanced ~0.8%,
/// paranoid ~2.5%). Only meaningful for VK-expressible ASCII letters.
pub(crate) fn human_should_typo() -> bool {
    match get_humanize_level() {
        0 | 1 => false,
        3 => rand_f64() < 0.025,
        _ => rand_f64() < 0.008,
    }
}

/// A random lowercase letter adjacent on the keyboard (approximate neighbors).
pub(crate) fn human_typo_char_for(ch: char) -> char {
    const NEIGHBORS: &[(char, &str)] = &[
        ('a', "sqwz"),
        ('b', "vghn"),
        ('c', "xdfv"),
        ('d', "serfcx"),
        ('e', "wrds34"),
        ('f', "drtgvc"),
        ('g', "ftyhbv"),
        ('h', "gyujnb"),
        ('i', "uojk89"),
        ('j', "huikmn"),
        ('k', "jilmn,"),
        ('l', "kop;."),
        ('m', "njk,"),
        ('n', "bhjm"),
        ('o', "iplk90"),
        ('p', "ol;0-"),
        ('q', "wa12"),
        ('r', "etdf45"),
        ('s', "awedxz"),
        ('t', "ryfg56"),
        ('u', "yijh78"),
        ('v', "cfgb"),
        ('w', "qesa23"),
        ('x', "zsdc"),
        ('y', "tugh67"),
        ('z', "asx"),
    ];
    let lower = ch.to_ascii_lowercase();
    for (c, n) in NEIGHBORS {
        if *c == lower {
            let bytes = n.as_bytes();
            return bytes[rand_u64() as usize % bytes.len()] as char;
        }
    }
    'e'
}

/// Positional jitter for landing points: humans don't hit the exact pixel.
pub(crate) fn human_jitter(mag: i32) -> (i32, i32) {
    if !humanize_active() || mag <= 0 {
        return (0, 0);
    }
    let m = match get_humanize_level() {
        1 => (mag / 2).max(1),
        3 => mag * 2,
        _ => mag,
    };
    let j = || ((rand_f64() * 2.0 - 1.0) * m as f64).round() as i32;
    (j(), j())
}

/// A curved mouse path from (x1,y1) to (x2,y2): quadratic Bezier with a
/// random-ish control point offset perpendicular to the travel direction,
/// eased in time (slow start/end, fast middle) — like a real hand. Falls
/// back to the straight line when humanization is off.
pub(crate) fn human_path(x1: i32, y1: i32, x2: i32, y2: i32, steps: i32) -> Vec<(i32, i32)> {
    let steps = steps.clamp(2, 60) as usize;
    let mut pts = Vec::with_capacity(steps + 1);
    if !humanize_active() {
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            pts.push((
                x1 + ((x2 - x1) as f32 * t) as i32,
                y1 + ((y2 - y1) as f32 * t) as i32,
            ));
        }
        return pts;
    }
    let dx = (x2 - x1) as f32;
    let dy = (y2 - y1) as f32;
    let dist = (dx * dx + dy * dy).sqrt().max(1.0);
    // Control point: midpoint + perpendicular offset proportional to distance
    // (bigger arcs for bigger moves), randomly signed, with jitter per point.
    let bend = match get_humanize_level() {
        1 => 0.08,
        3 => 0.45,
        _ => 0.22,
    } * dist
        * (if rand_f64() < 0.5 { -1.0 } else { 1.0 });
    let cx = x1 as f32 + dx / 2.0 - dy / dist * bend;
    let cy = y1 as f32 + dy / 2.0 + dx / dist * bend;
    let jitter_mag = match get_humanize_level() {
        1 => 0,
        3 => 3,
        _ => 2,
    };
    for i in 0..=steps {
        // ease-in-out time warp: positions bunch at both ends like a real
        // hand accelerating then decelerating.
        let t = i as f32 / steps as f32;
        let te = if t < 0.5 {
            2.0 * t * t
        } else {
            1.0 - 2.0 * (1.0 - t) * (1.0 - t)
        };
        let mt = 1.0 - te;
        let px = mt * mt * x1 as f32 + 2.0 * mt * te * cx + te * te * x2 as f32;
        let py = mt * mt * y1 as f32 + 2.0 * mt * te * cy + te * te * y2 as f32;
        if jitter_mag > 0 {
            let j = human_jitter(jitter_mag);
            pts.push(((px + j.0 as f32) as i32, (py + j.1 as f32) as i32));
        } else {
            pts.push((px as i32, py as i32));
        }
    }
    pts
}

/// Non-Windows fallbacks: every entry point returns a clear error so the rest
/// of the agent compiles unchanged on other platforms.
#[cfg(not(windows))]
mod stubs {
    use tauri::Webview;

    use crate::webview_manager::WebviewManager;

    pub(crate) async fn page_to_screen(
        _state: &WebviewManager,
        _wv: &Webview,
        _tab_id: &str,
        _x: f64,
        _y: f64,
    ) -> Result<(i32, i32), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) async fn viewport_to_screen(
        _state: &WebviewManager,
        _wv: &Webview,
        _tab_id: &str,
        _x: f64,
        _y: f64,
    ) -> Result<(i32, i32), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) fn ensure_foreground(_wv: &Webview) -> Result<(), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) fn mouse_move_to(_x: i32, _y: i32) -> Result<(), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) fn mouse_click_at(_x: i32, _y: i32, _button: &str) -> Result<(), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) fn mouse_click_at_fixed(_x: i32, _y: i32, _button: &str) -> Result<(), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) fn mouse_wheel_at(_x: i32, _y: i32, _dy: i32) -> Result<(), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) fn mouse_drag(
        _x1: i32,
        _y1: i32,
        _x2: i32,
        _y2: i32,
        _steps: i32,
    ) -> Result<(), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) fn press_key(_key: &str) -> Result<(), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) fn type_text(_text: &str) -> Result<(), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{GlobalFree, HWND, POINT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows_sys::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_UNICODETEXT};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, SendInput, VkKeyScanW, KEYBDINPUT, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, VK_CONTROL,
        VK_MENU, VK_SHIFT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, SetCursorPos, SetForegroundWindow,
    };

    /// Small delay between physical input events so Windows processes each.
    fn pause(ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    /// Convert page coordinates (CSS px from the element list) to physical
    /// screen coordinates for the given tab's webview.
    ///
    /// screen = client-origin + (webview-rect-offset + page − scroll) × dpr,
    /// where client-origin is the window's client area top-left and the
    /// webview-rect offset accounts for the sidebar/address-bar chrome the
    /// webview sits to the right of and below — plus any letterbox offset from
    /// a `resize_viewport` override.
    pub(crate) async fn page_to_screen(
        state: &WebviewManager,
        wv: &Webview,
        tab_id: &str,
        x: f64,
        y: f64,
    ) -> Result<(i32, i32), String> {
        to_screen(state, wv, tab_id, x, y, true).await
    }

    /// Convert TOP-VIEWPORT coordinates (CSS px, as returned by the bridge's
    /// `elementCenter`/`viewportRectOf` — frame boxes stacked, no scrolls) to
    /// physical screen coordinates. Unlike page_to_screen this must NOT
    /// subtract the top-level scroll: the input already is viewport-relative,
    /// and subtracting it (plus the inner-frame scrolls the old pageRectOf
    /// added) made real clicks land offset by the scroll amount on scrolled
    /// same-origin iframes.
    pub(crate) async fn viewport_to_screen(
        state: &WebviewManager,
        wv: &Webview,
        tab_id: &str,
        x: f64,
        y: f64,
    ) -> Result<(i32, i32), String> {
        to_screen(state, wv, tab_id, x, y, false).await
    }

    async fn to_screen(
        state: &WebviewManager,
        wv: &Webview,
        tab_id: &str,
        x: f64,
        y: f64,
        subtract_scroll: bool,
    ) -> Result<(i32, i32), String> {
        // The page point is about to become a REAL click/drag target. While a
        // chrome-rendered overlay (settings / library / about) hides the
        // content, every page webview is parked off-screen and that screen
        // point is one of the overlay's own buttons — refuse before any
        // coordinate is produced, not just before the event is sent.
        if let Some(why) = crate::webview_manager::content_hidden_blocker(state) {
            return Err(why);
        }
        // Bridge-snapshotted native getters (page scripts can replace
        // window.scrollX / redefine devicePixelRatio to desync the danger gate
        // from the coordinate math).
        let metrics = eval_webview(wv, "window.__xbr.viewportMetricsJson()").await?;
        // eval results that are JSON.stringify'd strings come back double-encoded
        // (the JS string itself is JSON-encoded); unwrap one layer.
        let m = match metrics {
            serde_json::Value::String(s) => {
                serde_json::from_str::<serde_json::Value>(&s).unwrap_or(serde_json::Value::Null)
            }
            other => other,
        };
        let m = m
            .as_object()
            .ok_or_else(|| "metrics parse failed".to_string())?;
        let sx = if subtract_scroll {
            m.get("sx").and_then(|v| v.as_i64()).unwrap_or(0) as f64
        } else {
            0.0
        };
        let sy = if subtract_scroll {
            m.get("sy").and_then(|v| v.as_i64()).unwrap_or(0) as f64
        } else {
            0.0
        };
        // PAGE dpr = window scale factor × page zoom. Page CSS px render at
        // this ratio; window-logical offsets (the webview rect) scale by the
        // scale factor ONLY — mixing the two (the old single-dpr form) made
        // every click drift by rect.x·sf·(zoom−1) whenever zoom ≠ 1.
        let page_dpr = m
            .get("dpr")
            .and_then(|v| v.as_f64())
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(1.0)
            .clamp(0.1, 16.0);
        let sf = wv.window().scale_factor().unwrap_or(1.0).clamp(0.1, 16.0);

        // The webview's effective position inside the window client area
        // (logical px) — the content rect, or the letterboxed viewport when a
        // resize_viewport override is active.
        let rect = state
            .webview_rect(tab_id)
            .unwrap_or_else(|_| state.content_rect());

        // Keep real OS input inside the page viewport. Page-reported
        // coordinates are untrusted (a compromised page can spoof
        // elementCenter/getBoundingClientRect), and page coordinates of an
        // element below the fold would otherwise land on whatever sits at
        // that screen point — another app, the browser chrome, the taskbar.
        // CSS px per window-logical px is the page zoom (page_dpr / sf).
        let zoom = (page_dpr / sf).max(0.01);
        let viewport_w = rect.width / zoom;
        let viewport_h = rect.height / zoom;
        let vx = x - sx;
        let vy = y - sy;
        // No tolerance: allowing a negative vx let a slightly-out-of-view
        // coordinate pass while the real click landed outside the checked box.
        const EDGE_SLOP: f64 = 0.0;
        if !vx.is_finite()
            || !vy.is_finite()
            || vx < -EDGE_SLOP
            || vy < -EDGE_SLOP
            || vx > viewport_w + EDGE_SLOP
            || vy > viewport_h + EDGE_SLOP
        {
            return Err(format!(
                "页面坐标 ({:.0}, {:.0}) 不在可视区域内（视口 {:.0}×{:.0}）。请先滚动到目标元素，再重试真实输入操作。",
                x, y, viewport_w, viewport_h
            ));
        }

        let window = wv.window();
        let hwnd = window.hwnd().map_err(|e| e.to_string())?;
        let hwnd = hwnd.0 as HWND;
        let mut origin = POINT { x: 0, y: 0 };
        unsafe {
            let _ = ClientToScreen(hwnd, &mut origin);
        }
        let sx_phys = (origin.x as f64 + (rect.x * sf + (x - sx) * page_dpr).round())
            .clamp(i32::MIN as f64, i32::MAX as f64) as i32;
        let sy_phys = (origin.y as f64 + (rect.y * sf + (y - sy) * page_dpr).round())
            .clamp(i32::MIN as f64, i32::MAX as f64) as i32;
        Ok((sx_phys, sy_phys))
    }

    /// Bring the tab's window to the foreground so real input lands in it.
    ///
    /// `SetForegroundWindow` can be refused by the OS (background process,
    /// foreground-lock timeout) — if we sent input anyway it would hit
    /// whatever app IS foregrounded, so verify the switch actually happened
    /// (retry once) and abort with an error otherwise.
    ///
    /// Every real-input path passes through here before its first event —
    /// keystrokes included, which never go through `to_screen`. That makes it
    /// the one gate for the chrome's modal overlays too: while one is open
    /// (`set_content_hidden(true)`) the page webviews are off-screen and the
    /// overlay's own buttons sit where the page used to be.
    pub(crate) fn ensure_foreground(wv: &Webview) -> Result<(), String> {
        {
            use tauri::Manager;
            if let Some(why) = wv
                .app_handle()
                .try_state::<WebviewManager>()
                .and_then(|state| crate::webview_manager::content_hidden_blocker(&state))
            {
                return Err(why);
            }
        }
        let hwnd = wv.window().hwnd().map_err(|e| e.to_string())?.0 as HWND;
        for _ in 0..2 {
            unsafe {
                let _ = SetForegroundWindow(hwnd);
            }
            std::thread::sleep(Duration::from_millis(50));
            let fg = unsafe { GetForegroundWindow() };
            if fg == hwnd {
                // The top-level window being foreground is not enough: the
                // keyboard focus may still sit in the chrome (address bar /
                // sidebar), which is a separate WebView. Hand focus to the
                // target page webview or SendInput types into the address bar.
                if let Err(e) = wv.set_focus() {
                    return Err(format!("无法将键盘焦点交给目标页面: {e}"));
                }
                std::thread::sleep(Duration::from_millis(10));
                return Ok(());
            }
        }
        Err(format!(
            "无法将浏览器窗口切换到前台 (hwnd {:?}) — 已中止输入，避免误操作其他应用",
            hwnd
        ))
    }

    /// Move the real system cursor to absolute screen coordinates.
    pub(crate) fn mouse_move_to(x: i32, y: i32) -> Result<(), String> {
        let ok = unsafe { SetCursorPos(x, y) };
        if ok == 0 {
            let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(format!(
                "SetCursorPos({},{}) failed: win32 error {}",
                x, y, err
            ));
        }
        pause(20);
        Ok(())
    }

    /// Click at screen coordinates with the real cursor. The landing point is
    /// jittered a pixel or two (humans never hit the exact center twice).
    pub(crate) fn mouse_click_at(x: i32, y: i32, button: &str) -> Result<(), String> {
        let (jx, jy) = human_jitter(2);
        mouse_move_to(x + jx, y + jy)?;
        click_here(button)
    }

    /// Click at screen coordinates WITHOUT jitter — the OS double-click
    /// hit-test window is a small square around the FIRST click (SM_CXDOUBLECLK
    /// / SM_CYDOUBLECLK, typically 4px), so two independently jittered clicks
    /// can land far enough apart that Windows reports two single clicks.
    pub(crate) fn mouse_click_at_fixed(x: i32, y: i32, button: &str) -> Result<(), String> {
        mouse_move_to(x, y)?;
        click_here(button)
    }

    /// The press/release half of a click at the cursor's current position.
    fn click_here(button: &str) -> Result<(), String> {
        let (down, up) = match button {
            "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
            _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        };
        send_mouse(down, 0)?;
        pause(40);
        send_mouse(up, 0)?;
        Ok(())
    }

    /// Scroll the wheel at screen coordinates; `dy` is in notches (positive
    /// scrolls up, matching the agent tool's convention).
    pub(crate) fn mouse_wheel_at(x: i32, y: i32, dy: i32) -> Result<(), String> {
        mouse_move_to(x, y)?;
        let delta = dy.saturating_mul(120);
        send_mouse(MOUSEEVENTF_WHEEL, delta as u32)?;
        Ok(())
    }

    /// Real drag: press the left button at (x1, y1), travel a curved (Bezier,
    /// eased, jittered) path to (x2, y2), release. Used for sliders,
    /// drag-and-drop, and canvas drawing.
    pub(crate) fn mouse_drag(x1: i32, y1: i32, x2: i32, y2: i32, steps: i32) -> Result<(), String> {
        let steps = steps.clamp(2, 50);
        // Approach the start on a curved path like a hand would.
        for (px, py) in human_path(x1 + 24, y1 - 18, x1, y1, steps / 2) {
            if input_aborted() {
                return Err("拖拽已中止（超时/取消）".into());
            }
            if unsafe { SetCursorPos(px, py) } == 0 {
                let _ = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            }
            pause(8);
        }
        pause(30);
        send_mouse(MOUSEEVENTF_LEFTDOWN, 0)?;
        for (px, py) in human_path(x1, y1, x2, y2, steps) {
            if input_aborted() {
                // Never leave the physical left button stuck down.
                let _ = send_mouse(MOUSEEVENTF_LEFTUP, 0);
                return Err("拖拽已中止（超时/取消）".into());
            }
            if unsafe { SetCursorPos(px, py) } == 0 {
                let _ = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            }
            pause(human_type_delay(10).max(4));
        }
        pause(50);
        send_mouse(MOUSEEVENTF_LEFTUP, 0)?;
        Ok(())
    }

    fn send_mouse(flags: u32, mouse_data: u32) -> Result<(), String> {
        let input = windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT {
            r#type: windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_MOUSE,
            Anonymous: windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        send_inputs(&[input])
    }

    /// Type a string on the real keyboard. ASCII chars go through VK codes
    /// (with Shift for capitals/punctuation); chars the VK table can't express
    /// (CJK, emoji) fall back to clipboard paste (Ctrl+V). Consecutive
    /// non-VK chars are batched into ONE paste instead of one per char —
    /// pasting per character made long Chinese sentences painfully slow.
    ///
    /// The paste path overwrites the clipboard, so the user's content is
    /// snapshotted and put back afterwards (`paste_text`); every key the
    /// sequence holds down is released again even when a keystroke fails
    /// mid-way (`HeldMods`).
    pub(crate) fn type_text(text: &str) -> Result<(), String> {
        let mut paste_buf = String::new();
        for ch in text.chars() {
            if input_aborted() {
                return Err("输入已中止（超时/取消），后续字符未键入".into());
            }
            // VkKeyScanW takes a UTF-16 code unit — casting a non-BMP char
            // truncates it to a completely different BMP character, which the
            // layout can sometimes type (wrong character, no paste fallback).
            let scanned = if (ch as u32) <= 0xFFFF {
                unsafe { VkKeyScanW(ch as u16) }
            } else {
                -1
            };
            if scanned == -1 {
                paste_buf.push(ch);
            } else {
                flush_paste_buf(&mut paste_buf)?;
                let vk = (scanned & 0xFF) as u16;
                // VkKeyScanW's high byte packs the modifiers: 1=Shift,
                // 2=Ctrl, 4=Alt, 0x80=dead-key. AltGr (right Alt) is reported
                // as Ctrl+Alt (6) — treating ANY nonzero modifier as Shift
                // (the old form) typed "q" for "@" on German layouts, etc.
                let mods = (scanned >> 8) & 0xFF;
                let needs_shift = mods & 1 != 0;
                let needs_ctrl_alt = mods & 6 == 6; // AltGr
                                                    // Humanized typing: occasional typo on simple letters —
                                                    // wrong (neighbor) key, short pause, backspace, correction —
                                                    // then continue. Behaviorally indistinguishable from a person.
                let mut held = HeldMods::default();
                if human_should_typo() && ch.is_ascii_alphabetic() && !needs_shift {
                    let typo_vk = human_typo_char_for(ch).to_ascii_uppercase() as u16;
                    held.press(typo_vk)?;
                    pause(human_type_delay(45));
                    held.release_last()?;
                    pause(human_type_delay(180).max(90));
                    held.press(0x08)?; // VK_BACK
                    pause(human_type_delay(35));
                    held.release_last()?;
                    pause(human_type_delay(120).max(60));
                }
                // Modifier order: Ctrl+Alt (AltGr) first, then Shift, then the
                // key; released in reverse.
                if needs_ctrl_alt {
                    held.press(VK_CONTROL)?;
                    pause(human_type_delay(10));
                    held.press(VK_MENU)?;
                    pause(human_type_delay(10));
                }
                if needs_shift {
                    held.press(VK_SHIFT)?;
                    pause(human_type_delay(10));
                }
                held.press(vk)?;
                pause(human_type_delay(35).max(8));
                held.release_last()?;
                pause(human_type_delay(10).max(4));
                held.release_all()?;
                // Inter-key hesitation: the dominant human signal (bursty,
                // long-tailed) — skipped entirely when humanize=off.
                pause(human_type_delay(60).clamp(4, 600));
            }
        }
        flush_paste_buf(&mut paste_buf)?;
        Ok(())
    }

    /// Paste any accumulated clipboard-typed characters as one Ctrl+V.
    fn flush_paste_buf(buf: &mut String) -> Result<(), String> {
        if buf.is_empty() {
            return Ok(());
        }
        paste_text(buf)?;
        buf.clear();
        Ok(())
    }

    /// Press a key or modifier COMBO on the real keyboard. Accepts single keys
    /// ("Enter", "a") and combos ("ctrl+shift+i", "alt+f4", "ctrl+a", "ctrl++").
    pub(crate) fn press_key(key: &str) -> Result<(), String> {
        // Strip leading modifiers instead of splitting on '+': the plus key
        // itself is written "+" or "ctrl++", and the old split turned those
        // into an empty main key ("empty key" / "only modifiers"). '-' stays a
        // legitimate main key ("ctrl+-" zooms out). Normalize spaces around
        // '+' first so models may write "ctrl + a".
        let compact = key
            .replace(" + ", "+")
            .replace("+ ", "+")
            .replace(" +", "+");
        let mut rest = compact.trim();
        let mut mods: Vec<u16> = Vec::new();
        loop {
            let lower = rest.to_ascii_lowercase();
            let (vk, prefix_len) = if lower.starts_with("ctrl+") {
                (VK_CONTROL, 5)
            } else if lower.starts_with("control+") {
                (VK_CONTROL, 8)
            } else if lower.starts_with("shift+") {
                (VK_SHIFT, 6)
            } else if lower.starts_with("alt+") {
                (VK_MENU, 4)
            } else if lower.starts_with("meta+") {
                (0x5B, 5) // VK_LWIN
            } else if lower.starts_with("win+") || lower.starts_with("cmd+") {
                (0x5B, 4)
            } else {
                break;
            };
            mods.push(vk);
            rest = rest[prefix_len..].trim_start();
        }
        if rest.is_empty() {
            return Err("empty key".into());
        }
        // '+' is Shift+'=' on the common layouts: VkKeyScan strips the
        // modifier, so map it explicitly and hold Shift unless already down.
        let (main, needs_shift) = if rest == "+" {
            (0xBBu16, !mods.contains(&VK_SHIFT)) // VK_OEM_PLUS
        } else {
            let vk = vk_of_key(&rest.to_ascii_lowercase())
                .ok_or_else(|| format!("无法识别的按键: {}", rest))?;
            (vk, false)
        };
        if needs_shift {
            mods.push(VK_SHIFT);
        }
        // Modifier keys pressed first (in order) and released in reverse.
        // HeldMods re-sends every release a failed event leaves outstanding,
        // so a stuck Ctrl / Shift / main key can't leak into the user's own
        // typing.
        let mut held = HeldMods::default();
        for &m in &mods {
            held.press(m)?;
            pause(15);
        }
        held.press(main)?;
        pause(40);
        held.release_last()?;
        while held.held_count() > 0 {
            held.release_last()?;
            pause(15);
        }
        Ok(())
    }

    // Test seam for `key_event`: the real one is a bare SendInput, which a
    // unit test must neither fire nor depend on. The key-sequence tests
    // install a recorder here for their own thread; everywhere else it is
    // unset and the real event goes out. (Plain comment: doc comments can't
    // attach to a macro.)
    #[cfg(test)]
    type KeyEventStub = Box<dyn FnMut(u16, bool) -> Result<(), String>>;

    #[cfg(test)]
    thread_local! {
        static KEY_EVENT_STUB: std::cell::RefCell<Option<KeyEventStub>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Send one keyboard event. SendInput FAILS silently to the caller when
    /// injection is blocked (UIPI vs an elevated foreground window, secure
    /// desktop, group policy) — ignoring that made type_text/press_key
    /// return Ok(()) with ZERO keys delivered, and the agent proceeded on a
    /// false success. The return count is checked instead.
    fn key_event(vk: u16, up: bool) -> Result<(), String> {
        #[cfg(test)]
        if let Some(stubbed) =
            KEY_EVENT_STUB.with(|stub| stub.borrow_mut().as_mut().map(|send| send(vk, up)))
        {
            return stubbed;
        }
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
        let input = windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT {
            r#type: windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
            Anonymous: windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        send_inputs(&[input])
    }

    fn send_inputs(
        inputs: &[windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT],
    ) -> Result<(), String> {
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT>()
                    as i32,
            )
        };
        if sent != inputs.len() as u32 {
            return Err("SendInput failed".into());
        }
        Ok(())
    }

    /// The keys a key sequence currently holds down. The happy path releases
    /// them through [`HeldMods::release_last`]; `Drop` then re-sends whatever
    /// is still held when the sequence bails out mid-way — a `?` right after
    /// "Ctrl down" used to leave the physical Ctrl (or Shift / Alt, or the
    /// main key itself, auto-repeating) stuck down for the user's own typing.
    #[derive(Default)]
    struct HeldMods {
        vks: Vec<u16>,
    }

    impl HeldMods {
        /// Press `vk` (down event) and remember it as held.
        fn press(&mut self, vk: u16) -> Result<(), String> {
            key_event(vk, false)?;
            self.vks.push(vk);
            Ok(())
        }

        /// Release the most recently pressed key (up event). A key whose up
        /// event failed stays recorded, so `Drop` retries it.
        fn release_last(&mut self) -> Result<(), String> {
            let Some(vk) = self.vks.last().copied() else {
                return Ok(());
            };
            key_event(vk, true)?;
            self.vks.pop();
            Ok(())
        }

        /// Release everything still held, newest first.
        fn release_all(&mut self) -> Result<(), String> {
            while self.held_count() > 0 {
                self.release_last()?;
            }
            Ok(())
        }

        fn held_count(&self) -> usize {
            self.vks.len()
        }
    }

    impl Drop for HeldMods {
        fn drop(&mut self) {
            // Best effort: a release failing here means SendInput already
            // failed on the path that led into `drop`.
            while let Some(vk) = self.vks.last().copied() {
                if key_event(vk, true).is_err() {
                    break;
                }
                self.vks.pop();
            }
        }
    }

    // --- clipboard snapshot / restore (for paste_text) -------------------------
    //
    // paste_text is the only way to type characters the keyboard layout can't
    // produce (CJK, emoji), and it has to OVERWRITE the clipboard to do it —
    // which used to destroy whatever the user had copied. The displaced
    // content is snapshotted before the first paste and put back afterwards.

    /// Formats snapshotted before a paste. Each is delivered as a global
    /// memory handle (HGLOBAL) — the only shape that can be copied byte-wise
    /// and handed back with SetClipboardData. Handle-typed formats (CF_BITMAP,
    /// metafiles, CF_HDROP) are deliberately left out: reading those handles
    /// as memory would be undefined. Text plus the bitmap and the rich-text /
    /// HTML flavors browsers and Office put next to it covers what people
    /// actually keep on the clipboard.
    static SNAPSHOT_FORMATS: std::sync::LazyLock<Vec<u32>> = std::sync::LazyLock::new(|| {
        let mut formats = vec![CF_UNICODETEXT as u32, CF_DIB as u32, CF_DIBV5 as u32];
        for name in ["HTML Format", "Rich Text Format"] {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            // Zero = registration failed (out of atoms); that flavor is then
            // simply not restored.
            let id = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
            if id != 0 {
                formats.push(id);
            }
        }
        formats
    });

    /// The user's clipboard content as it was before our pastes.
    struct ClipboardSnapshot {
        formats: Vec<(u32, Vec<u8>)>,
    }

    /// The displaced clipboard waiting to be put back, and the ticket of the
    /// paste that currently owes the restore. Process-global ON PURPOSE:
    /// consecutive pastes (the next `type_text` call, a sibling tool) must
    /// reuse the FIRST paste's snapshot — the second paste displaces the first
    /// one's text, not the user's content, so "restoring" what it saw would
    /// leave the user's clipboard holding whatever the agent typed.
    struct RestoreQueue {
        slot: Option<(ClipboardSnapshot, u64)>,
        tickets: u64,
    }

    impl RestoreQueue {
        /// The snapshot owed by the paste in flight, taking one now (through
        /// `save`, with the clipboard open) when none is pending.
        fn track(&mut self, save: impl FnOnce() -> ClipboardSnapshot) -> &ClipboardSnapshot {
            &self.slot.get_or_insert_with(|| (save(), 0)).0
        }

        /// Stamp the paste in flight as the one whose restorer may act — every
        /// later paste supersedes it. Returns the new ticket.
        fn stamp(&mut self) -> u64 {
            self.tickets += 1;
            if let Some(slot) = self.slot.as_mut() {
                slot.1 = self.tickets;
            }
            self.tickets
        }

        /// Take the snapshot for `ticket`'s restorer. None when a later paste
        /// superseded it: that paste's restorer owns the restore now.
        fn take(&mut self, ticket: u64) -> Option<ClipboardSnapshot> {
            if self.slot.as_ref().is_some_and(|slot| slot.1 == ticket) {
                self.slot.take().map(|slot| slot.0)
            } else {
                None
            }
        }
    }

    static RESTORE_QUEUE: parking_lot::Mutex<RestoreQueue> =
        parking_lot::Mutex::new(RestoreQueue {
            slot: None,
            tickets: 0,
        });

    /// Copy one clipboard format's memory. Call with the clipboard open. None
    /// when the format is absent or not delivered as memory.
    fn read_clipboard_format(format: u32) -> Option<Vec<u8>> {
        unsafe {
            if IsClipboardFormatAvailable(format) == 0 {
                return None;
            }
            let handle = GetClipboardData(format);
            if handle.is_null() {
                return None;
            }
            let size = GlobalSize(handle);
            if size == 0 {
                return None;
            }
            let src = GlobalLock(handle) as *const u8;
            if src.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(src, size).to_vec();
            let _ = GlobalUnlock(handle);
            Some(bytes)
        }
    }

    /// Snapshot the formats this build can restore. Call with the clipboard
    /// open, before it is emptied.
    fn save_clipboard() -> ClipboardSnapshot {
        ClipboardSnapshot {
            formats: SNAPSHOT_FORMATS
                .iter()
                .filter_map(|f| read_clipboard_format(*f).map(|bytes| (*f, bytes)))
                .collect(),
        }
    }

    /// Hand a snapshot back. Call with the clipboard open and emptied;
    /// flavors that fail to be re-set are skipped.
    fn restore_clipboard_formats(snapshot: &ClipboardSnapshot) {
        for (format, bytes) in &snapshot.formats {
            unsafe {
                let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
                if handle.is_null() {
                    continue;
                }
                let dst = GlobalLock(handle) as *mut u8;
                if dst.is_null() {
                    let _ = GlobalFree(handle);
                    continue;
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                let _ = GlobalUnlock(handle);
                if SetClipboardData(*format, handle).is_null() {
                    let _ = GlobalFree(handle);
                }
            }
        }
    }

    /// Put the user's clipboard back — only while it still holds what OUR
    /// paste wrote (`ours_seq`). A different sequence number means the user
    /// (or another app) changed the clipboard since, and theirs wins.
    fn restore_clipboard(snapshot: &ClipboardSnapshot, ours_seq: u32) {
        unsafe {
            if GetClipboardSequenceNumber() != ours_seq {
                return;
            }
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return;
            }
            let _ = EmptyClipboard();
            restore_clipboard_formats(snapshot);
            let _ = CloseClipboard();
        }
    }

    /// How long a paste's text stays on the clipboard before the displaced
    /// content is put back — and why it isn't immediate: the target app reads
    /// the clipboard only when it gets round to the Ctrl+V keystroke. A busy
    /// page can take a long moment to do that, and restoring sooner made it
    /// paste the USER'S old clipboard text (or nothing at all) instead of
    /// what was typed. The wait runs on its own thread, so typing itself
    /// pays no delay.
    const CLIPBOARD_RESTORE_DELAY_MS: u64 = 2_500;

    /// Put the clipboard back [`CLIPBOARD_RESTORE_DELAY_MS`] after paste
    /// `ticket` — unless a later paste has superseded that ticket by then.
    fn schedule_clipboard_restore(ticket: u64, ours_seq: u32) {
        let spawned = std::thread::Builder::new()
            .name("xbr-clipboard-restore".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(CLIPBOARD_RESTORE_DELAY_MS));
                // (A plain `let`, so the queue lock is gone before the
                // clipboard work below — a paste in flight never waits on it.)
                let snapshot = RESTORE_QUEUE.lock().take(ticket);
                if let Some(snapshot) = snapshot {
                    restore_clipboard(&snapshot, ours_seq);
                }
            });
        if spawned.is_err() {
            // No thread to do it later — do it now rather than never.
            let snapshot = RESTORE_QUEUE.lock().take(ticket);
            if let Some(snapshot) = snapshot {
                restore_clipboard(&snapshot, ours_seq);
            }
        }
    }

    /// Put a string on the clipboard and paste it (Ctrl+V). Used for
    /// characters/strings (CJK etc.) that have no virtual-key code.
    ///
    /// This overwrites the user's clipboard, so what was there is snapshotted
    /// first and put back afterwards — shared across consecutive pastes
    /// (`RestoreQueue`) and deferred past the keystroke
    /// (`CLIPBOARD_RESTORE_DELAY_MS`).
    fn paste_text(text: &str) -> Result<(), String> {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let (ticket, ours_seq) = unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return Err("OpenClipboard failed".into());
            }
            let size = (utf16.len() + 1) * 2;
            let h = GlobalAlloc(GMEM_MOVEABLE, size);
            if h.is_null() {
                let _ = CloseClipboard();
                return Err("GlobalAlloc failed".into());
            }
            let dst = GlobalLock(h) as *mut u16;
            if dst.is_null() {
                // Locking failed: the allocation is still uninitialized —
                // handing it to SetClipboardData anyway (the old behavior)
                // pasted GARBAGE. Bail out cleanly instead.
                let _ = GlobalFree(h);
                let _ = CloseClipboard();
                return Err("GlobalLock failed".into());
            }
            for (i, u) in utf16.iter().enumerate() {
                *dst.add(i) = *u;
            }
            *dst.add(utf16.len()) = 0; // NUL terminator
            let _ = GlobalUnlock(h);

            // The clipboard is about to be emptied — remember what's on it.
            // The queue stays locked through the write so a pending restorer
            // can't put the old content back between our EmptyClipboard and
            // SetClipboardData.
            let mut queue = RESTORE_QUEUE.lock();
            let snapshot = queue.track(save_clipboard);
            let _ = EmptyClipboard();
            if SetClipboardData(CF_UNICODETEXT.into(), h).is_null() {
                let _ = GlobalFree(h);
                // Nothing was pasted — put the displaced content straight back.
                restore_clipboard_formats(snapshot);
                let _ = CloseClipboard();
                return Err("SetClipboardData failed".into());
            }
            let ticket = queue.stamp();
            drop(queue);
            let seq = GetClipboardSequenceNumber();
            let _ = CloseClipboard();
            (ticket, seq)
        };
        // The paste is only read once the target gets round to the keystroke,
        // so the restore has to outlive this call — and survive an abort
        // mid-combo. Schedule it before any key goes out.
        schedule_clipboard_restore(ticket, ours_seq);
        // Ctrl+V. HeldMods re-sends the releases when a keystroke fails
        // mid-combo, so Ctrl can't stay stuck down.
        let mut held = HeldMods::default();
        held.press(VK_CONTROL)?;
        pause(20);
        held.press('V' as u16)?;
        pause(30);
        held.release_last()?;
        pause(20);
        held.release_last()?;
        pause(20);
        Ok(())
    }

    /// Map a key name (or single character) to a Windows virtual-key code.
    fn vk_of_key(key: &str) -> Option<u16> {
        let k = key.trim().to_ascii_lowercase();
        let named = match k.as_str() {
            "enter" | "return" => Some(0x0D),     // VK_RETURN
            "escape" | "esc" => Some(0x1B),       // VK_ESCAPE
            "tab" => Some(0x09),                  // VK_TAB
            "backspace" => Some(0x08),            // VK_BACK
            "delete" | "del" => Some(0x2E),       // VK_DELETE
            "insert" => Some(0x2D),               // VK_INSERT
            "home" => Some(0x24),                 // VK_HOME
            "end" => Some(0x23),                  // VK_END
            "pageup" | "pgup" => Some(0x21),      // VK_PRIOR
            "pagedown" | "pgdn" => Some(0x22),    // VK_NEXT
            "up" | "arrowup" => Some(0x26),       // VK_UP
            "down" | "arrowdown" => Some(0x28),   // VK_DOWN
            "left" | "arrowleft" => Some(0x25),   // VK_LEFT
            "right" | "arrowright" => Some(0x27), // VK_RIGHT
            "space" | " " => Some(0x20),          // VK_SPACE
            // Explicit minus-key mapping: VkKeyScanW resolves '-' via the
            // current keyboard layout (wrong on non-US layouts, e.g. DE) —
            // pin it to VK_OEM_MINUS like the letters/digits above.
            "-" | "_" => Some(0xBD),           // VK_OEM_MINUS
            "shift" => Some(0x10),             // VK_SHIFT
            "control" | "ctrl" => Some(0x11),  // VK_CONTROL
            "alt" => Some(0x12),               // VK_MENU
            "capslock" | "caps" => Some(0x14), // VK_CAPITAL
            _ => None,
        };
        if let Some(vk) = named {
            return Some(vk);
        }
        // F1..F12
        if let Some(num) = k.strip_prefix('f').and_then(|s| s.parse::<u16>().ok()) {
            if (1..=12).contains(&num) {
                return Some(0x70 + num - 1); // VK_F1 + n
            }
        }
        // Single character: letters/digits use their ASCII VK codes; other
        // punctuation resolves via VkKeyScanW.
        if k.len() == 1 {
            let c = k.as_bytes()[0];
            if c.is_ascii_alphabetic() {
                return Some(c.to_ascii_uppercase() as u16);
            }
            if c.is_ascii_digit() {
                return Some(c as u16);
            }
            let vk = unsafe { VkKeyScanW(c as u16) };
            if vk != -1 {
                return Some((vk & 0xFF) as u16);
            }
        }
        None
    }

    #[cfg(test)]
    mod clipboard_tests {
        use super::*;

        fn snap(tag: &str) -> ClipboardSnapshot {
            ClipboardSnapshot {
                formats: vec![(13, tag.as_bytes().to_vec())],
            }
        }

        fn text_of(snapshot: &ClipboardSnapshot) -> &str {
            std::str::from_utf8(&snapshot.formats[0].1).unwrap()
        }

        /// Pure bookkeeping only — nothing here touches the real clipboard.
        /// Consecutive pastes all owe the FIRST paste's snapshot (the user's
        /// clipboard), and only the latest paste's restorer may act.
        #[test]
        fn restore_queue_keeps_the_users_snapshot_across_pastes() {
            let mut q = RestoreQueue {
                slot: None,
                tickets: 0,
            };
            // First paste: snapshots the user's clipboard.
            let t1 = {
                let owed = q.track(|| snap("user text"));
                assert_eq!(text_of(owed), "user text");
                q.stamp()
            };
            // A second paste lands before the first restore: it must reuse
            // that snapshot (what IT displaces is the first paste's text).
            let t2 = {
                let owed = q.track(|| panic!("must reuse the pending snapshot"));
                assert_eq!(text_of(owed), "user text");
                q.stamp()
            };
            assert_ne!(t1, t2);
            // The superseded restorer does nothing; the latest one restores
            // the user's content — not the first paste's text.
            assert!(q.take(t1).is_none(), "superseded ticket must not act");
            assert_eq!(text_of(&q.take(t2).unwrap()), "user text");
            assert!(q.take(t2).is_none(), "consumed exactly once");

            // After a restore the next paste snapshots afresh.
            let t3 = {
                let owed = q.track(|| snap("new copy"));
                assert_eq!(text_of(owed), "new copy");
                q.stamp()
            };
            assert_eq!(text_of(&q.take(t3).unwrap()), "new copy");
        }

        /// The snapshot list is memory-backed formats only — a handle-typed
        /// format read as memory would be undefined.
        #[test]
        fn snapshot_formats_exclude_handle_typed_formats() {
            let formats = SNAPSHOT_FORMATS.clone();
            assert!(formats.contains(&(CF_UNICODETEXT as u32)));
            assert!(formats.contains(&(CF_DIB as u32)) && formats.contains(&(CF_DIBV5 as u32)));
            // CF_BITMAP(2), CF_METAFILEPICT(3), CF_HDROP(15): never.
            for handle_typed in [2u32, 3, 15] {
                assert!(!formats.contains(&handle_typed));
            }
            // Registered ids start at 0xC000; whatever registered is listed
            // once each.
            for id in formats.iter().copied().filter(|f| *f >= 0xC000) {
                assert_eq!(formats.iter().filter(|&&f| f == id).count(), 1);
            }
        }
    }

    /// The key a sequence leaves down (`HeldMods`), driven through
    /// [`KEY_EVENT_STUB`]: nothing here reaches the real keyboard.
    #[cfg(test)]
    mod held_key_tests {
        use super::*;

        thread_local! {
            /// The events the stub DELIVERED, in order: (vk, is_up).
            static DELIVERED: std::cell::RefCell<Vec<(u16, bool)>> =
                const { std::cell::RefCell::new(Vec::new()) };
            /// 0-based indices of the ATTEMPTED events the stub rejects.
            static FAIL_AT: std::cell::RefCell<Vec<usize>> =
                const { std::cell::RefCell::new(Vec::new()) };
            static ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }

        /// Installs the recorder for this thread; uninstalls it on drop.
        struct Recorder;

        impl Recorder {
            fn new(fail_at: &[usize]) -> Self {
                FAIL_AT.with(|f| *f.borrow_mut() = fail_at.to_vec());
                KEY_EVENT_STUB.with(|stub| {
                    *stub.borrow_mut() = Some(Box::new(|vk, up| {
                        let attempt = ATTEMPTS.with(|n| n.replace(n.get() + 1));
                        if FAIL_AT.with(|f| f.borrow().contains(&attempt)) {
                            return Err("SendInput failed".into());
                        }
                        DELIVERED.with(|log| log.borrow_mut().push((vk, up)));
                        Ok(())
                    }));
                });
                Recorder
            }

            fn delivered() -> Vec<(u16, bool)> {
                DELIVERED.with(|log| log.borrow().clone())
            }
        }

        impl Drop for Recorder {
            fn drop(&mut self) {
                KEY_EVENT_STUB.with(|stub| *stub.borrow_mut() = None);
                DELIVERED.with(|log| *log.borrow_mut() = Vec::new());
                FAIL_AT.with(|f| *f.borrow_mut() = Vec::new());
                ATTEMPTS.with(|n| n.set(0));
            }
        }

        /// The keys a delivered log leaves physically down.
        fn still_held(delivered: &[(u16, bool)]) -> Vec<u16> {
            let mut held: Vec<u16> = Vec::new();
            for &(vk, up) in delivered {
                if up {
                    held.retain(|k| *k != vk);
                } else if !held.contains(&vk) {
                    held.push(vk);
                }
            }
            held
        }

        /// The happy path: modifiers first, the main key, then everything
        /// let go of in reverse.
        #[test]
        fn combo_releases_every_key_it_pressed() {
            let _rec = Recorder::new(&[]);
            let main = vk_of_key("i").unwrap();
            assert!(press_key("ctrl+shift+i").is_ok());
            let delivered = Recorder::delivered();
            assert_eq!(
                delivered,
                vec![
                    (VK_CONTROL, false),
                    (VK_SHIFT, false),
                    (main, false),
                    (main, true),
                    (VK_SHIFT, true),
                    (VK_CONTROL, true),
                ]
            );
            assert!(still_held(&delivered).is_empty());
        }

        /// The main key's DOWN fails once Ctrl and Shift are already out (the
        /// `?` returns early): both must be let go of on the way out — they
        /// used to stay down for the user's own typing.
        #[test]
        fn early_return_releases_the_modifiers_already_down() {
            let _rec = Recorder::new(&[2]);
            assert!(press_key("ctrl+shift+i").is_err());
            let delivered = Recorder::delivered();
            assert_eq!(
                delivered,
                vec![
                    (VK_CONTROL, false),
                    (VK_SHIFT, false),
                    (VK_SHIFT, true),
                    (VK_CONTROL, true),
                ],
                "nothing pressed after the failure but the two releases"
            );
            assert!(still_held(&delivered).is_empty());
        }

        /// A release that fails is retried by the drop: the sequence still
        /// reports the failure, and no key stays down.
        #[test]
        fn failed_release_is_retried() {
            let _rec = Recorder::new(&[3]);
            assert!(press_key("ctrl+shift+i").is_err());
            let delivered = Recorder::delivered();
            assert!(
                still_held(&delivered).is_empty(),
                "nothing left down: {delivered:?}"
            );
            assert_eq!(delivered.last(), Some(&(VK_CONTROL, true)));
        }

        /// When the retry fails too (injection is blocked for good) the drop
        /// gives up instead of spinning.
        #[test]
        fn drop_gives_up_when_the_retry_fails_too() {
            let _rec = Recorder::new(&[3, 4]);
            assert!(press_key("ctrl+shift+i").is_err());
            assert_eq!(ATTEMPTS.with(|n| n.get()), 5);
        }
    }
}

// --- async offload wrappers ---------------------------------------------------
//
// The Windows implementations below sleep between keystrokes / drag steps
// (tens of ms each) and paste via the clipboard: a long `type_text` blocks
// its tokio worker for the entire duration, starving every other task on that
// worker (MCP server, other commands, timers). These wrappers move the
// blocking work to the spawn_blocking pool.

/// Async wrapper for [`type_text`] (see module note above). The caller that
/// wants timeout-abort uses [`type_text_with`] and keeps the twin
/// [`InputSeq`]; this convenience wrapper owns a private sequence.
pub(crate) async fn type_text_async(text: String) -> Result<(), String> {
    type_text_with(InputSeq::new(), text).await
}

/// [`type_text_async`] with a caller-held abort token: on `with_timeout`
/// expiry the caller aborts exactly THIS sequence (see [`InputSeq`]).
pub(crate) async fn type_text_with(seq: InputSeq, text: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || run_with_seq(&seq, || type_text(&text)))
        .await
        .map_err(|e| format!("输入任务失败: {}", e))?
}

/// Async wrapper for [`press_key`] (see module note above).
pub(crate) async fn press_key_async(key: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || press_key(&key))
        .await
        .map_err(|e| format!("输入任务失败: {}", e))?
}

/// Run one blocking real-input step on the blocking pool.
///
/// The Win32 helpers sleep between events (`pause`, plus `ensure_foreground`'s
/// two 50ms probes), so calling them straight from an async fn parked a tokio
/// worker for the whole sequence — every real click cost a worker ~150–250ms,
/// and that worker is shared with the MCP server, timers and other commands.
pub(crate) async fn blocking_input<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| format!("输入任务失败: {}", e))?
}

/// The three real-input wrappers below run [`ensure_foreground`] INSIDE the same
/// blocking step as the input itself.
///
/// `ensure_foreground` exists so a failed window switch aborts instead of
/// sending events into whatever app the user is actually looking at. Calling it
/// in a separate `await` left a window — the user Alt-Tabs between the check and
/// the input — in which that guarantee did not hold, and the keystrokes landed
/// in another application. `mouse_click`/`mouse_move`/`mouse_wheel` already do
/// it atomically inside one closure.
pub(crate) async fn press_key_with_foreground(wv: Webview, key: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_foreground(&wv)?;
        press_key(&key)
    })
    .await
    .map_err(|e| format!("输入任务失败: {}", e))?
}

pub(crate) async fn type_text_with_foreground(
    seq: InputSeq,
    wv: Webview,
    text: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_foreground(&wv)?;
        run_with_seq(&seq, || type_text(&text))
    })
    .await
    .map_err(|e| format!("输入任务失败: {}", e))?
}

pub(crate) async fn mouse_drag_with_foreground(
    seq: InputSeq,
    wv: Webview,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    steps: i32,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_foreground(&wv)?;
        run_with_seq(&seq, || mouse_drag(x1, y1, x2, y2, steps))
    })
    .await
    .map_err(|e| format!("输入任务失败: {}", e))?
}

#[cfg(test)]
mod seq_tests {
    use super::*;

    /// The per-sequence token replaces the old global flag; these are the
    /// two races it must not have:
    /// 1. aborting one sequence must not touch a concurrent other;
    /// 2. starting a new sequence must never "reset" (resume) an aborted one.
    #[test]
    fn abort_is_per_sequence_with_no_global_reset() {
        let a = InputSeq::new();
        let b = InputSeq::new();
        a.abort();
        assert!(a.aborted(), "A aborted by its own token");
        assert!(!b.aborted(), "race 1: aborting A must not stop B");
        // A later sequence starting must not clear A (the old reset race).
        let _c = InputSeq::new();
        assert!(a.aborted(), "race 2: A stays aborted");
        // The thread-local poll: outside a sequence → false; inside B's
        // section, A's abort must not leak.
        assert!(!input_aborted(), "no sequence installed on this thread");
        let b_unaffected = run_with_seq(&b, || {
            a.abort();
            !input_aborted()
        });
        assert!(b_unaffected, "A's abort must not leak into B's section");
        assert!(!input_aborted(), "cleared after the sequence ends");
    }
}
