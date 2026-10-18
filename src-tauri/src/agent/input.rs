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
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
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
        let metrics = eval_webview(
            wv,
            "JSON.stringify({sx: Math.round(window.scrollX||0), sy: Math.round(window.scrollY||0), dpr: window.devicePixelRatio||1})",
        )
        .await?;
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
            .unwrap_or(1.0)
            .max(0.25);
        let sf = wv.window().scale_factor().unwrap_or(1.0).max(0.25);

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
        const EDGE_SLOP: f64 = 4.0;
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
        Ok((
            origin.x + (rect.x * sf + (x - sx) * page_dpr).round() as i32,
            origin.y + (rect.y * sf + (y - sy) * page_dpr).round() as i32,
        ))
    }

    /// Bring the tab's window to the foreground so real input lands in it.
    ///
    /// `SetForegroundWindow` can be refused by the OS (background process,
    /// foreground-lock timeout) — if we sent input anyway it would hit
    /// whatever app IS foregrounded, so verify the switch actually happened
    /// (retry once) and abort with an error otherwise.
    pub(crate) fn ensure_foreground(wv: &Webview) -> Result<(), String> {
        let hwnd = wv.window().hwnd().map_err(|e| e.to_string())?.0 as HWND;
        for _ in 0..2 {
            unsafe {
                let _ = SetForegroundWindow(hwnd);
            }
            std::thread::sleep(Duration::from_millis(50));
            let fg = unsafe { GetForegroundWindow() };
            if fg == hwnd {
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
                if human_should_typo() && ch.is_ascii_alphabetic() && !needs_shift {
                    let typo_vk = human_typo_char_for(ch).to_ascii_uppercase() as u16;
                    key_event(typo_vk, false)?;
                    pause(human_type_delay(45));
                    key_event(typo_vk, true)?;
                    pause(human_type_delay(180).max(90));
                    key_event(0x08, false)?; // VK_BACK
                    pause(human_type_delay(35));
                    key_event(0x08, true)?;
                    pause(human_type_delay(120).max(60));
                }
                // Modifier order: Ctrl+Alt (AltGr) first, then Shift, then the
                // key; released in reverse.
                if needs_ctrl_alt {
                    key_event(VK_CONTROL, false)?;
                    pause(human_type_delay(10));
                    key_event(VK_MENU, false)?;
                    pause(human_type_delay(10));
                }
                if needs_shift {
                    key_event(VK_SHIFT, false)?;
                    pause(human_type_delay(10));
                }
                key_event(vk, false)?;
                pause(human_type_delay(35).max(8));
                key_event(vk, true)?;
                pause(human_type_delay(10).max(4));
                if needs_shift {
                    key_event(VK_SHIFT, true)?;
                }
                if needs_ctrl_alt {
                    key_event(VK_MENU, true)?;
                    key_event(VK_CONTROL, true)?;
                }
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
        for &m in &mods {
            key_event(m, false)?;
            pause(15);
        }
        key_event(main, false)?;
        pause(40);
        key_event(main, true)?;
        for &m in mods.iter().rev() {
            key_event(m, true)?;
            pause(15);
        }
        Ok(())
    }

    /// Send one keyboard event. SendInput FAILS silently to the caller when
    /// injection is blocked (UIPI vs an elevated foreground window, secure
    /// desktop, group policy) — ignoring that made type_text/press_key
    /// return Ok(()) with ZERO keys delivered, and the agent proceeded on a
    /// false success. The return count is checked instead.
    fn key_event(vk: u16, up: bool) -> Result<(), String> {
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

    /// Put a string on the clipboard and paste it (Ctrl+V). Used for
    /// characters/strings (CJK etc.) that have no virtual-key code.
    fn paste_text(text: &str) -> Result<(), String> {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        unsafe {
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
            let _ = EmptyClipboard();
            if SetClipboardData(CF_UNICODETEXT.into(), h).is_null() {
                let _ = GlobalFree(h);
                let _ = CloseClipboard();
                return Err("SetClipboardData failed".into());
            }
            let _ = CloseClipboard();
        }
        // Ctrl+V
        key_event(VK_CONTROL, false)?;
        pause(20);
        key_event('V' as u16, false)?;
        pause(30);
        key_event('V' as u16, true)?;
        pause(20);
        key_event(VK_CONTROL, true)?;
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

/// [`mouse_drag`] with a caller-held abort token (see [`InputSeq`]) — each
/// interpolated step sleeps, so a long drag needs the timeout-abort path.
pub(crate) async fn mouse_drag_with(
    seq: InputSeq,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    steps: i32,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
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
