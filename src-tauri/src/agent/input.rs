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

// --- coordinate hardening (pure, cross-platform unit-testable) --------------

pub(crate) const MIN_PAGE_DPR: f64 = 0.25;
pub(crate) const MAX_PAGE_DPR: f64 = 8.0;

/// Validate bridge-native `devicePixelRatio` against the engine's window
/// `scale_factor()` and the tab's mirrored zoom factor. Never trust a page's
/// `window.devicePixelRatio` override (`1e308`, `0.001`, etc.) to scale input.
pub(crate) fn validate_metrics_dpr(
    page_dpr: f64,
    scale_factor: f64,
    tab_zoom: Option<f64>,
) -> Result<f64, String> {
    if !page_dpr.is_finite() || !(MIN_PAGE_DPR..=MAX_PAGE_DPR).contains(&page_dpr) {
        return Err(format!(
            "页面 devicePixelRatio 异常（{}），已拒绝真实输入坐标换算",
            page_dpr
        ));
    }
    if !scale_factor.is_finite() || !(0.25..=8.0).contains(&scale_factor) {
        return Err(format!(
            "窗口 scale_factor 异常（{}），已拒绝真实输入",
            scale_factor
        ));
    }
    let zoom_ratio = page_dpr / scale_factor;
    if !zoom_ratio.is_finite() || !(0.25..=5.0).contains(&zoom_ratio) {
        return Err("页面缩放比例超出合理范围，已拒绝真实输入".to_string());
    }
    if let Some(z) = tab_zoom.filter(|z| z.is_finite() && *z > 0.0) {
        let rel = zoom_ratio / z;
        // Allow small transient lag while WebView2 dispatches ZoomFactorChanged,
        // but refuse a desynced scale (e.g. spoofed dpr that disagrees with zoom).
        if !(0.75..=1.34).contains(&rel) {
            return Err(format!(
                "页面 DPR（{}）与引擎 scale_factor×zoom（{}）不一致，已拒绝真实输入",
                page_dpr,
                scale_factor * z
            ));
        }
    }
    Ok(page_dpr)
}

/// Strict viewport test with EDGE_SLOP = 0: negative coordinates and points on
/// or beyond the right/bottom edge are ALL outside (never onto browser chrome).
pub(crate) fn viewport_contains_point(vx: f64, vy: f64, viewport_w: f64, viewport_h: f64) -> bool {
    vx.is_finite()
        && vy.is_finite()
        && viewport_w.is_finite()
        && viewport_h.is_finite()
        && viewport_w > 0.0
        && viewport_h > 0.0
        && vx >= 0.0
        && vy >= 0.0
        && vx < viewport_w
        && vy < viewport_h
}

fn checked_rounded_i64(v: f64) -> Result<i64, String> {
    if !v.is_finite() || v.abs() > i32::MAX as f64 {
        return Err("屏幕坐标换算溢出（坐标值超出安全范围）".to_string());
    }
    Ok(v.round() as i64)
}

/// Compute `origin + rect_offset + content_offset` in rounded physical pixels
/// using i64 `checked_add` and `i32::try_from` (never `as i32` wrap-around or a
/// saturating debug/release discrepancy).
pub(crate) fn checked_screen_coord(
    origin: i32,
    rect_offset: f64,
    content_offset: f64,
) -> Result<i32, String> {
    let a = checked_rounded_i64(rect_offset)?;
    let b = checked_rounded_i64(content_offset)?;
    let sum = (origin as i64)
        .checked_add(a)
        .and_then(|s| s.checked_add(b))
        .ok_or_else(|| "屏幕坐标 i64 checked_add 溢出".to_string())?;
    i32::try_from(sum).map_err(|_| "屏幕坐标超出 i32 范围".to_string())
}

/// Cross-check that a computed screen point falls inside the target page
/// webview's physical placement rect (inclusive right/bottom by 1px for rounding;
/// independent of window foreground state). Final click-time WindowFromPoint is strict.
pub(crate) fn screen_point_in_physical_rect(
    px: i32,
    py: i32,
    origin: (i32, i32),
    rect_phys: (f64, f64, f64, f64),
) -> Result<bool, String> {
    let left = (origin.0 as i64)
        .checked_add(checked_rounded_i64(rect_phys.0)?)
        .ok_or_else(|| "左边界 checked_add 溢出".to_string())?;
    let top = (origin.1 as i64)
        .checked_add(checked_rounded_i64(rect_phys.1)?)
        .ok_or_else(|| "上边界 checked_add 溢出".to_string())?;
    let right = left
        .checked_add(checked_rounded_i64(rect_phys.2)?)
        .ok_or_else(|| "右边界 checked_add 溢出".to_string())?;
    let bottom = top
        .checked_add(checked_rounded_i64(rect_phys.3)?)
        .ok_or_else(|| "下边界 checked_add 溢出".to_string())?;
    Ok((px as i64) >= left && (px as i64) <= right && (py as i64) >= top && (py as i64) <= bottom)
}

// --- shared chord parsing & OS shortcut blocklist (pure, cross-platform) ----

/// ONE shared chord parser used by BOTH `press_key` (real keyboard execution)
/// and `key_press_is_blocked` (tool gate) so parsing can never diverge.
/// Returns `(modifier_names_in_press_order, case_preserved_trimmed_main_key)`.
/// Modifier names are canonical (`ctrl`, `shift`, `alt`, `meta` — `control`→`ctrl`,
/// `win`/`cmd`→`meta`). Whitespace after each modifier `+` and around the main
/// key is trimmed with full Unicode `trim` semantics (`\t`, `\n`, `\u{A0}`…).
fn split_chord(key: &str) -> (Vec<&'static str>, String) {
    let mut rest = key.trim();
    let mut mods: Vec<&'static str> = Vec::new();
    loop {
        let lower = rest.to_ascii_lowercase();
        let matched = [
            ("control", "ctrl"),
            ("ctrl", "ctrl"),
            ("shift", "shift"),
            ("alt", "alt"),
            ("meta", "meta"),
            ("win", "meta"),
            ("cmd", "meta"),
        ]
        .into_iter()
        .find_map(|(name, canon)| {
            let after = lower.strip_prefix(name)?;
            let ws_len = after.len() - after.trim_start().len();
            let after_ws = &after[ws_len..];
            after_ws
                .starts_with('+')
                .then_some((name.len() + ws_len + 1, canon))
        });
        let Some((consume, canon)) = matched else {
            break;
        };
        mods.push(canon);
        rest = rest[consume..].trim_start();
        if rest.is_empty() {
            // Dangling trailing '+' after modifiers (e.g. `"ctrl+"`): keep '+'
            // itself as the main key rather than losing it (mirrors bridge).
            return (mods, "+".to_string());
        }
        // Note: a literal "+" main key ("ctrl++") leaves rest == "+", which
        // matches NO `<mod>+` prefix above, so the loop exits with main = "+".
    }
    (mods, rest.trim().to_string())
}

/// Sorted, deduped modifier names + lowercase main key (gate-facing view of
/// [`split_chord`]).
fn normalized_chord(key: &str) -> (Vec<&'static str>, String) {
    let (mut mods, main) = split_chord(key);
    mods.sort_unstable();
    mods.dedup();
    let main_lower = main.to_ascii_lowercase();
    // Canonicalize aliases accepted by vk_of_key_pure (e.g. f04, control) so
    // block checks see the exact key that press_key will send.
    let canonical_main = match main_lower.as_str() {
        "control" => "ctrl".to_string(),
        "escape" => "escape".to_string(),
        _ => vk_of_key_pure(&main_lower)
            .map(|(vk, _)| match vk {
                0x09 => "tab".to_string(),
                0x1B => "escape".to_string(),
                0x70..=0x7B => format!("f{}", vk - 0x70 + 1),
                _ => main_lower.clone(),
            })
            .unwrap_or(main_lower),
    };
    (mods, canonical_main)
}

/// Whether a key chord is window/OS-level and must be refused by tools:
/// bare Win/Meta/Cmd, any Win/Cmd/Meta combo, `alt+f4`, `alt+tab`,
/// `alt+esc`/`alt+escape`, `ctrl+w`, `ctrl+shift+w`, `ctrl+esc`/`ctrl+escape`
/// and their `ctrl+shift` variants. Tab/newline/Unicode-whitespace padding
/// after modifiers cannot bypass it because it shares `press_key`'s parser.
pub(crate) fn key_press_is_blocked(key: &str) -> bool {
    let (mods, main) = normalized_chord(key);
    if mods.contains(&"meta") {
        return true;
    }
    if mods.is_empty() && matches!(main.as_str(), "win" | "meta" | "cmd") {
        return true;
    }
    matches!(
        (mods.as_slice(), main.as_str()),
        (["alt"], "f4")
            | (["alt"], "tab")
            | (["alt", "shift"], "tab")
            | (["alt"], "esc")
            | (["alt"], "escape")
            | (["alt", "shift"], "esc")
            | (["alt", "shift"], "escape")
            | (["ctrl"], "w")
            | (["ctrl", "shift"], "w")
            | (["ctrl"], "esc")
            | (["ctrl"], "escape")
            | (["ctrl", "shift"], "esc")
            | (["ctrl", "shift"], "escape")
    )
}

/// Decode `VkKeyScanW`'s `SHORT` return: low byte virtual-key, high-byte shift
/// state (bit0 = Shift, bits 1|2 = Ctrl+Alt → AltGr). Returns
/// `(vk, needs_shift, needs_altgr)`; `None` for -1 / zero VK.
#[cfg_attr(not(windows), allow(dead_code))]
fn decode_vk_key_scan(scanned: i16) -> Option<(u16, bool, bool)> {
    if scanned == -1 {
        return None;
    }
    let vk = (scanned as u16) & 0xFF;
    let state = ((scanned as u16) >> 8) & 0xFF;
    if vk == 0 {
        return None;
    }
    Some((vk, state & 1 != 0, state & 6 == 6))
}

/// Pure key-name → `(virtual_key, needs_shift)` mapping (no Win32 calls):
/// named keys, F1..F12, ASCII letters (case-preserving Shift!), digits and
/// explicit `+`/`=`/`_`/`-` mappings. Other single characters return `None`
/// so Windows resolves them via the active layout's `VkKeyScanW`.
#[cfg_attr(not(windows), allow(dead_code))]
fn vk_of_key_pure(key: &str) -> Option<(u16, bool)> {
    let k = key.trim().to_ascii_lowercase();
    let named: Option<(u16, bool)> = match k.as_str() {
        "enter" | "return" => Some((0x0D, false)),     // VK_RETURN
        "escape" | "esc" => Some((0x1B, false)),       // VK_ESCAPE
        "tab" => Some((0x09, false)),                  // VK_TAB
        "backspace" => Some((0x08, false)),            // VK_BACK
        "delete" | "del" => Some((0x2E, false)),       // VK_DELETE
        "insert" => Some((0x2D, false)),               // VK_INSERT
        "home" => Some((0x24, false)),                 // VK_HOME
        "end" => Some((0x23, false)),                  // VK_END
        "pageup" | "pgup" => Some((0x21, false)),      // VK_PRIOR
        "pagedown" | "pgdn" => Some((0x22, false)),    // VK_NEXT
        "up" | "arrowup" => Some((0x26, false)),       // VK_UP
        "down" | "arrowdown" => Some((0x28, false)),   // VK_DOWN
        "left" | "arrowleft" => Some((0x25, false)),   // VK_LEFT
        "right" | "arrowright" => Some((0x27, false)), // VK_RIGHT
        "space" => Some((0x20, false)),                // VK_SPACE
        // Explicit minus/plus key mapping (layout-pinned VK_OEM_MINUS / PLUS).
        "-" => Some((0xBD, false)),
        "_" => Some((0xBD, true)),
        "+" => Some((0xBB, true)),
        "=" => Some((0xBB, false)),
        "shift" => Some((0x10, false)),                // VK_SHIFT
        "control" | "ctrl" => Some((0x11, false)),     // VK_CONTROL
        "alt" => Some((0x12, false)),                  // VK_MENU
        "capslock" | "caps" => Some((0x14, false)),    // VK_CAPITAL
        "meta" | "win" | "cmd" => Some((0x5B, false)), // VK_LWIN
        _ => None,
    };
    if let Some(n) = named {
        return Some(n);
    }
    if let Some(num) = k.strip_prefix('f').and_then(|s| s.parse::<u16>().ok()) {
        if (1..=12).contains(&num) {
            return Some((0x70 + num - 1, false));
        }
    }
    let trimmed = key.trim();
    if trimmed.len() == 1 {
        let c = trimmed.as_bytes()[0];
        if c.is_ascii_alphabetic() {
            return Some((c.to_ascii_uppercase() as u16, c.is_ascii_uppercase()));
        }
        if c.is_ascii_digit() {
            return Some((c as u16, false));
        }
    }
    None
}

/// Clamp a point into screen rectangle `(left, top, right, bottom)` shrunk
/// inward by `margin` px on every side (`right`/`bottom` exclusive). Falls back
/// to the rectangle midpoint if the rectangle is narrower than the margin.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn clamp_point_to_rect(
    px: i32,
    py: i32,
    rect: (i32, i32, i32, i32),
    margin: i32,
) -> (i32, i32) {
    let (left, top, right, bottom) = rect;
    let m = margin.max(0) as i64;
    let (l, r) = (left as i64 + m, right as i64 - m - 1);
    let (t, b) = (top as i64 + m, bottom as i64 - m - 1);
    let (lo_x, hi_x) = if l <= r {
        (l, r)
    } else {
        let mid = (left as i64 + right as i64) / 2;
        (mid, mid)
    };
    let (lo_y, hi_y) = if t <= b {
        (t, b)
    } else {
        let mid = (top as i64 + bottom as i64) / 2;
        (mid, mid)
    };
    let cx = (px as i64).clamp(lo_x, hi_x);
    let cy = (py as i64).clamp(lo_y, hi_y);
    (cx as i32, cy as i32)
}

/// Clamp every point of a mouse path/curve into the target page WebView rect.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn clamp_path_to_rect(
    points: &[(i32, i32)],
    rect: (i32, i32, i32, i32),
    margin: i32,
) -> Vec<(i32, i32)> {
    points
        .iter()
        .map(|&(x, y)| clamp_point_to_rect(x, y, rect, margin))
        .collect()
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
    use std::collections::HashMap;
    use std::sync::LazyLock;
    use std::time::Duration;
    use tauri::Manager;
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC;
    use windows_sys::Win32::Foundation::{GlobalFree, HWND, POINT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows_sys::Win32::System::Ole::{
        CF_BITMAP, CF_DIB, CF_DIBV5, CF_DSPBITMAP, CF_DSPENHMETAFILE, CF_DSPMETAFILEPICT,
        CF_ENHMETAFILE, CF_HDROP, CF_METAFILEPICT, CF_OWNERDISPLAY, CF_UNICODETEXT,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, SendInput, VkKeyScanW, KEYBDINPUT, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, VK_CONTROL,
        VK_MENU, VK_SHIFT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetForegroundWindow, GetGUIThreadInfo, IsChild, IsWindow, SetCursorPos,
        SetForegroundWindow, WindowFromPoint, GA_ROOT, GUITHREADINFO,
    };

    /// Small delay between physical input events so Windows processes each.
    fn pause(ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    // --- target focus / foreground watch (H11) -------------------------------

    #[derive(Clone)]
    struct InputWatch {
        wv: Webview,
        tab_id: String,
        main_hwnd: usize,
        host_hwnd: usize,
    }

    thread_local! {
        static INPUT_WATCH: std::cell::RefCell<Option<InputWatch>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Clears the thread-local watch on entry and exit so blocking-pool thread
    /// reuse can NEVER inherit a previous sequence's target window/tab.
    pub(super) struct WatchScope;
    impl WatchScope {
        pub(super) fn new() -> Self {
            INPUT_WATCH.with(|w| *w.borrow_mut() = None);
            Self
        }
    }
    impl Drop for WatchScope {
        fn drop(&mut self) {
            INPUT_WATCH.with(|w| *w.borrow_mut() = None);
        }
    }

    fn current_watch() -> Option<InputWatch> {
        INPUT_WATCH.with(|w| w.borrow().clone())
    }

    static HOST_HWND_CACHE: LazyLock<parking_lot::Mutex<HashMap<String, usize>>> =
        LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

    fn target_tab_id(state: &WebviewManager, wv: &Webview) -> Result<String, String> {
        let label = wv.label();
        if let Some(id) = label.strip_prefix("tab-") {
            return Ok(id.to_string());
        }
        let active = state
            .active_id()
            .ok_or_else(|| "当前没有活动标签页".to_string())?;
        let active_label = state
            .tab_webview(&active)
            .map_err(|e| e.to_string())?
            .label()
            .to_string();
        if active_label == label {
            Ok(active)
        } else {
            Err(format!("真实输入目标不是受管标签页 webview（{label}）"))
        }
    }

    fn page_host_hwnd(wv: &Webview, main_hwnd: HWND) -> Result<usize, String> {
        let key = wv.label().to_string();
        // Copy the cached value and release the mutex BEFORE any branch that may
        // lock it again. An `if let` scrutinee temporary guard lives through the
        // whole branch and would self-deadlock on `lock().remove(...)`.
        let cached = { HOST_HWND_CACHE.lock().get(&key).copied() };
        if let Some(h) = cached {
            let hwnd = h as HWND;
            if unsafe { IsWindow(hwnd) } != 0
                && (unsafe { IsChild(main_hwnd, hwnd) } != 0
                    || unsafe { GetAncestor(hwnd, GA_ROOT) } == main_hwnd)
            {
                return Ok(h);
            }
            HOST_HWND_CACHE.lock().remove(&key);
        }
        let (tx, rx) = std::sync::mpsc::channel::<Result<usize, String>>();
        wv.with_webview(move |platform| {
            let controller = platform.controller();
            let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
            let res = unsafe {
                controller.ParentWindow(&mut raw as *mut *mut core::ffi::c_void as *mut _)
            };
            let out = match res {
                Ok(()) => {
                    let _ = unsafe {
                        controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)
                    };
                    Ok(raw as usize)
                }
                Err(e) => Err(format!("WebView2 ParentWindow 查询失败: {}", e)),
            };
            let _ = tx.send(out);
        })
        .map_err(|e| format!("派发 WebView2 HWND 查询失败: {}", e))?;
        let host = rx
            .recv_timeout(Duration::from_millis(2000))
            .map_err(|_| "查询目标页面 WebView 容器 HWND 超时".to_string())??;
        if host == 0 || unsafe { IsWindow(host as HWND) } == 0 {
            return Err("目标页面 WebView 容器 HWND 无效".to_string());
        }
        if unsafe { IsChild(main_hwnd, host as HWND) } == 0
            && unsafe { GetAncestor(host as HWND, GA_ROOT) } != main_hwnd
        {
            return Err("页面 WebView 容器 HWND 不属于主窗口".to_string());
        }
        HOST_HWND_CACHE.lock().insert(key, host);
        Ok(host)
    }

    fn focus_belongs_to_host(host: HWND) -> bool {
        unsafe {
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(0, &mut info) == 0 || info.hwndFocus.is_null() {
                return false;
            }
            info.hwndFocus == host || IsChild(host, info.hwndFocus) != 0
        }
    }

    fn real_input_state_check(watch: &InputWatch) -> Result<(), String> {
        let state = watch
            .wv
            .app_handle()
            .try_state::<WebviewManager>()
            .ok_or_else(|| "WebviewManager 状态不可用，拒绝真实输入".to_string())?;
        if let Some(why) = crate::webview_manager::real_input_blocker(&state, &watch.tab_id) {
            return Err(why);
        }
        Ok(())
    }

    fn verify_screen_point(
        main_hwnd: HWND,
        host: HWND,
        x: i32,
        y: i32,
        strict_page_target: bool,
    ) -> Result<(), String> {
        let hit = unsafe { WindowFromPoint(POINT { x, y }) };
        if hit.is_null() {
            return Err(format!(
                "WindowFromPoint({x}, {y}) 未找到窗口，拒绝发送真实输入"
            ));
        }
        if unsafe { GetAncestor(hit, GA_ROOT) } != main_hwnd {
            return Err(format!(
                "屏幕落点 ({x}, {y}) 不在浏览器主窗口内（可能被其它应用窗口遮挡），已拒绝真实输入"
            ));
        }
        if strict_page_target && hit != host && unsafe { IsChild(host, hit) } == 0 {
            return Err(format!(
                "屏幕落点 ({x}, {y}) 不属于目标页面 WebView（可能落在地址栏/chrome/遮挡弹层上），已拒绝真实输入"
            ));
        }
        Ok(())
    }

    fn verify_watch(
        watch: &InputWatch,
        point: Option<(i32, i32)>,
        strict_page_target: bool,
    ) -> Result<(), String> {
        real_input_state_check(watch)?;
        let main_hwnd = watch.main_hwnd as HWND;
        if unsafe { GetForegroundWindow() } != main_hwnd {
            return Err(
                "输入期间浏览器前台窗口发生变化（用户切到其他窗口），已中止后续真实输入"
                    .to_string(),
            );
        }
        if !focus_belongs_to_host(watch.host_hwnd as HWND) {
            return Err(
                "输入期间键盘焦点离开目标页面 WebView（切到地址栏/其它控件/窗口），已中止真实输入"
                    .to_string(),
            );
        }
        if let Some((x, y)) = point {
            verify_screen_point(main_hwnd, watch.host_hwnd as HWND, x, y, strict_page_target)?;
        }
        Ok(())
    }

    fn verify_current_watch(
        point: Option<(i32, i32)>,
        strict_page_target: bool,
    ) -> Result<(), String> {
        match current_watch() {
            Some(w) => verify_watch(&w, point, strict_page_target),
            None => Ok(()),
        }
    }

    fn prepare_and_focus_watch(wv: &Webview) -> Result<InputWatch, String> {
        let state = wv
            .app_handle()
            .try_state::<WebviewManager>()
            .ok_or_else(|| "WebviewManager 状态不可用，拒绝真实输入".to_string())?;
        let tab_id = target_tab_id(&state, wv)?;
        if let Some(why) = crate::webview_manager::real_input_blocker(&state, &tab_id) {
            return Err(why);
        }
        let main_hwnd = wv.window().hwnd().map_err(|e| e.to_string())?.0 as HWND;
        let mut foreground = false;
        for _ in 0..2 {
            unsafe {
                let _ = SetForegroundWindow(main_hwnd);
            };
            pause(50);
            if unsafe { GetForegroundWindow() } == main_hwnd {
                foreground = true;
                break;
            }
        }
        if !foreground || unsafe { GetForegroundWindow() } != main_hwnd {
            return Err(format!(
                "无法将浏览器窗口切换到前台 (hwnd {:?}) — 已中止输入，避免误操作其他应用",
                main_hwnd
            ));
        }
        let host = page_host_hwnd(wv, main_hwnd)?;
        wv.set_focus()
            .map_err(|e| format!("目标页面 set_focus 失败: {}", e))?;
        let watch = InputWatch {
            wv: wv.clone(),
            tab_id,
            main_hwnd: main_hwnd as usize,
            host_hwnd: host,
        };
        for attempt in 0..25 {
            real_input_state_check(&watch)?;
            if unsafe { GetForegroundWindow() } != main_hwnd {
                return Err("焦点准备期间浏览器失去前台地位，已中止真实输入".to_string());
            }
            if focus_belongs_to_host(host as HWND) {
                return Ok(watch);
            }
            if attempt == 6 {
                let _ = wv.set_focus();
            }
            pause(20);
        }
        Err("无法确认键盘焦点落在目标页面 WebView（而非 chrome 地址栏/侧边栏）".to_string())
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
        // Refuse while chrome overlays hide content OR the target tab is not
        // the active tab (re-checked again inside the input blocking closure).
        if let Some(why) = crate::webview_manager::real_input_blocker(state, tab_id) {
            return Err(why);
        }
        // Native value return from the bridge's frozen viewportMetrics()
        // (init-time Window native scrollX/Y + devicePixelRatio getters), no
        // page-side JSON.stringify and no window.scrollX data property lookup.
        let metrics = eval_webview(wv, "window.__xbr.viewportMetrics()").await?;
        let m = match unwrap_json_string_compat(metrics) {
            serde_json::Value::Object(o) => o,
            _ => return Err("metrics parse failed".to_string()),
        };
        let raw_sx = m.get("sx").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let raw_sy = m.get("sy").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let (sx, sy) = if subtract_scroll {
            (raw_sx, raw_sy)
        } else {
            (0.0, 0.0)
        };
        let raw_dpr = m
            .get("dpr")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| "bridge viewportMetrics 缺少有效 dpr".to_string())?;
        let sf = wv.window().scale_factor().map_err(|e| e.to_string())?;
        let tab_zoom = state
            .list_info()
            .into_iter()
            .find(|t| t.id == tab_id)
            .map(|t| t.zoom);
        let page_dpr = validate_metrics_dpr(raw_dpr, sf, tab_zoom)?;
        if !sx.is_finite() || !sy.is_finite() {
            return Err("页面滚动偏移无效".to_string());
        }

        // The webview's effective position inside the window client area
        // (logical px). Window-logical offsets scale by scale_factor ONLY;
        // CSS page content scales by page_dpr / scale_factor.
        let rect = state
            .webview_rect(tab_id)
            .unwrap_or_else(|_| state.content_rect());
        let zoom = page_dpr / sf;
        let viewport_w = rect.width / zoom;
        let viewport_h = rect.height / zoom;
        let vx = x - sx;
        let vy = y - sy;
        // EDGE_SLOP = 0 and strict `<`: no negative tolerance and no edge pixel
        // on or beyond the webview boundary can pass.
        if !viewport_contains_point(vx, vy, viewport_w, viewport_h) {
            return Err(format!(
                "页面坐标 ({:.0}, {:.0}) 不在可视区域内（视口 {:.0}×{:.0}）。请先滚动到目标元素，再重试真实输入操作。",
                x, y, viewport_w, viewport_h
            ));
        }

        let window = wv.window();
        let hwnd = window.hwnd().map_err(|e| e.to_string())?;
        let hwnd = hwnd.0 as HWND;
        let mut origin = POINT { x: 0, y: 0 };
        if unsafe { ClientToScreen(hwnd, &mut origin) } == 0 {
            return Err("ClientToScreen 失败，无法确定目标窗口客户区原点".to_string());
        }
        let sx_phys = checked_screen_coord(origin.x, rect.x * sf, vx * page_dpr)?;
        let sy_phys = checked_screen_coord(origin.y, rect.y * sf, vy * page_dpr)?;
        // Cross-check the computed physical point lies inside the target page
        // webview's screen placement rect (not chrome's address bar or another
        // window's area). Final click-time WindowFromPoint + IsChild checks then
        // confirm actual window ownership at send time.
        if !screen_point_in_physical_rect(
            sx_phys,
            sy_phys,
            (origin.x, origin.y),
            (rect.x * sf, rect.y * sf, rect.width * sf, rect.height * sf),
        )? {
            return Err("换算后的屏幕落点超出目标页面 WebView 矩形".to_string());
        }
        Ok((sx_phys, sy_phys))
    }

    fn unwrap_json_string_compat(v: serde_json::Value) -> serde_json::Value {
        crate::webview_manager::unwrap_json_string(v)
    }

    /// Bring the tab's window to the foreground AND hand keyboard focus to the
    /// target PAGE WebView (not chrome's address bar / sidebar WebView). Verifies
    /// active_id, content_hidden, GetForegroundWindow and GetGUIThreadInfo focus
    /// ownership, and installs a thread-local InputWatch for this blocking
    /// sequence's subsequent input primitives. Runs synchronously inside the
    /// SAME blocking closure as the input it precedes.
    pub(crate) fn ensure_foreground(wv: &Webview) -> Result<(), String> {
        let watch = prepare_and_focus_watch(wv)?;
        INPUT_WATCH.with(|slot| *slot.borrow_mut() = Some(watch));
        Ok(())
    }

    /// Move the real system cursor to absolute screen coordinates. Requires
    /// the landing point to belong to the target page WebView (WindowFromPoint
    /// + IsChild, never chrome or another app).
    pub(crate) fn mouse_move_to(x: i32, y: i32) -> Result<(), String> {
        if input_aborted() {
            return Err("输入已中止（超时/取消），后续鼠标动作未发送".into());
        }
        verify_current_watch(Some((x, y)), true)?;
        if unsafe { SetCursorPos(x, y) } == 0 {
            let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(format!(
                "SetCursorPos({},{}) failed: win32 error {}",
                x, y, err
            ));
        }
        pause(20);
        verify_current_watch(Some((x, y)), true)
    }

    pub(crate) fn mouse_click_at(x: i32, y: i32, button: &str) -> Result<(), String> {
        let (jx, jy) = human_jitter(2);
        let tx = x.saturating_add(jx);
        let ty = y.saturating_add(jy);
        mouse_move_to(tx, ty)?;
        click_here(tx, ty, button)
    }

    pub(crate) fn mouse_click_at_fixed(x: i32, y: i32, button: &str) -> Result<(), String> {
        mouse_move_to(x, y)?;
        click_here(x, y, button)
    }

    /// Press/release at (x, y): re-verifies foreground + active tab + focus +
    /// WindowFromPoint ownership IMMEDIATELY before mouse-down (in this same
    /// blocking closure). Once down is sent, up is ALWAYS sent (never gated on
    /// focus, so a click-triggered focus change cannot stick a button down).
    fn click_here(x: i32, y: i32, button: &str) -> Result<(), String> {
        if input_aborted() {
            return Err("输入已中止（超时/取消），点击未发送".into());
        }
        let (down, up) = match button {
            "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
            _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        };
        verify_current_watch(Some((x, y)), true)?;
        send_mouse(down, 0)?;
        pause(40);
        send_mouse(up, 0)
    }

    pub(crate) fn mouse_wheel_at(x: i32, y: i32, dy: i32) -> Result<(), String> {
        if input_aborted() {
            return Err("输入已中止（超时/取消），滚轮未发送".into());
        }
        mouse_move_to(x, y)?;
        verify_current_watch(Some((x, y)), true)?;
        let delta = dy.saturating_mul(120);
        send_mouse(MOUSEEVENTF_WHEEL, delta as u32)
    }

    /// RAII holder for a physically held left mouse button during a drag.
    /// Any `?` return (focus/foreground/tab/content_hidden mismatch, cancel,
    /// SetCursorPos failure) releases the button in Drop, which never checks
    /// the input guard so the release itself is never suppressed.
    #[derive(Default)]
    struct HeldMouseButton {
        down: bool,
    }
    impl HeldMouseButton {
        fn press(&mut self) -> Result<(), String> {
            if input_aborted() {
                return Err("输入已中止（超时/取消），鼠标键未按下".into());
            }
            send_mouse(MOUSEEVENTF_LEFTDOWN, 0)?;
            self.down = true;
            Ok(())
        }
        fn release(&mut self) -> Result<(), String> {
            if !self.down {
                return Ok(());
            }
            let r = send_mouse(MOUSEEVENTF_LEFTUP, 0);
            if r.is_ok() {
                self.down = false;
            }
            r
        }
    }
    impl Drop for HeldMouseButton {
        fn drop(&mut self) {
            if self.down {
                let _ = send_mouse(MOUSEEVENTF_LEFTUP, 0);
                self.down = false;
            }
        }
    }

    pub(crate) fn mouse_drag(x1: i32, y1: i32, x2: i32, y2: i32, steps: i32) -> Result<(), String> {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;

        let steps = steps.clamp(2, 50);
        // Both endpoints must start inside the target page WebView.
        verify_current_watch(Some((x1, y1)), true)?;
        verify_current_watch(Some((x2, y2)), true)?;

        // Target page WebView screen rect (its container HWND placement):
        // clamp the pre-approach offset `(x1+24, y1-18)` and every Bezier
        // intermediate point inside it (2px margin), AND require strict
        // page-target ownership on EVERY step. The left button never drags
        // onto browser chrome, even near the viewport's top/side edges.
        let page_rect = current_watch().and_then(|w| {
            let mut r = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if unsafe { GetWindowRect(w.host_hwnd as HWND, &mut r) } == 0 {
                return None;
            }
            (r.right > r.left && r.bottom > r.top).then_some((r.left, r.top, r.right, r.bottom))
        });
        let constrain = |pts: Vec<(i32, i32)>| match page_rect {
            Some(r) => clamp_path_to_rect(&pts, r, 2),
            None => pts,
        };

        for (px, py) in constrain(human_path(x1 + 24, y1 - 18, x1, y1, steps / 2)) {
            if input_aborted() {
                return Err("拖拽已中止（超时/取消）".into());
            }
            verify_current_watch(Some((px, py)), true)?;
            if unsafe { SetCursorPos(px, py) } == 0 {
                return Err(format!("SetCursorPos({px}, {py}) 失败，已中止拖拽"));
            }
            pause(8);
        }
        pause(30);
        verify_current_watch(Some((x1, y1)), true)?;
        let mut button = HeldMouseButton::default();
        button.press()?;
        for (px, py) in constrain(human_path(x1, y1, x2, y2, steps)) {
            if input_aborted() {
                return Err("拖拽已中止（超时/取消），已释放鼠标键".into());
            }
            // Per-step foreground / active tab / content_hidden / target focus
            // and STRICT page-WebView landing verification (points clamped to
            // the WebView rect above). Mismatch drops `button` and releases
            // LEFTUP before returning Err.
            verify_current_watch(Some((px, py)), true)?;
            if unsafe { SetCursorPos(px, py) } == 0 {
                return Err(format!(
                    "拖拽移动 SetCursorPos({px}, {py}) 失败，已中止并释放鼠标键"
                ));
            }
            pause(human_type_delay(10).max(4));
        }
        pause(50);
        button.release()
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

    /// Type a string on the real keyboard. Re-verifies target focus, active
    /// tab, content_hidden and foreground per character AND before each key
    /// down via HeldMods; CJK/non-VK runs flush as small batches (<=16 chars)
    /// through paste_text (which also re-verifies before Ctrl+V). HeldMods
    /// releases all held keys on any error without re-checking the guard.
    pub(crate) fn type_text(text: &str) -> Result<(), String> {
        const PASTE_BATCH_CHARS: usize = 16;
        verify_current_watch(None, false)?;
        let mut paste_buf = String::new();
        for ch in text.chars() {
            if input_aborted() {
                return Err("输入已中止（超时/取消），后续字符未键入".into());
            }
            verify_current_watch(None, false)?;
            let scanned = if (ch as u32) <= 0xFFFF {
                unsafe { VkKeyScanW(ch as u16) }
            } else {
                -1
            };
            if scanned == -1 {
                paste_buf.push(ch);
                if paste_buf.chars().count() >= PASTE_BATCH_CHARS {
                    flush_paste_buf(&mut paste_buf)?;
                }
            } else {
                flush_paste_buf(&mut paste_buf)?;
                let vk = (scanned & 0xFF) as u16;
                let mods = (scanned >> 8) & 0xFF;
                let needs_shift = mods & 1 != 0;
                let needs_ctrl_alt = mods & 6 == 6;
                let mut held = HeldMods::default();
                if human_should_typo() && ch.is_ascii_alphabetic() && !needs_shift {
                    let typo_vk = human_typo_char_for(ch).to_ascii_uppercase() as u16;
                    held.press(typo_vk)?;
                    pause(human_type_delay(45));
                    held.release_last()?;
                    pause(human_type_delay(180).max(90));
                    held.press(0x08)?;
                    pause(human_type_delay(35));
                    held.release_last()?;
                    pause(human_type_delay(120).max(60));
                }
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
                pause(human_type_delay(60).clamp(4, 600));
            }
        }
        flush_paste_buf(&mut paste_buf)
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
    /// ("Enter", "a", "A", "_") and combos ("ctrl+shift+i", "alt+f4", "ctrl+a",
    /// "ctrl++", "ctrl + esc"). Uses the SAME chord parser as the tool gate's
    /// `key_press_is_blocked`, and preserves Shift/AltGr required by the main
    /// key itself (VkKeyScanW high byte / case-preserved single letters).
    pub(crate) fn press_key(key: &str) -> Result<(), String> {
        if input_aborted() {
            return Err("输入已中止（超时/取消），按键未发送".into());
        }
        verify_current_watch(None, false)?;
        let (mod_names, main_key) = super::split_chord(key);
        if main_key.is_empty() {
            return Err("empty key".into());
        }
        let mut mods: Vec<u16> = Vec::new();
        for m in mod_names {
            let vk = match m {
                "ctrl" => VK_CONTROL,
                "shift" => VK_SHIFT,
                "alt" => VK_MENU,
                _ => 0x5B, // VK_LWIN (meta/win/cmd)
            };
            if !mods.contains(&vk) {
                mods.push(vk);
            }
        }
        let (main, needs_shift, needs_altgr) =
            vk_and_mods_of_key(&main_key).ok_or_else(|| format!("无法识别的按键: {}", main_key))?;
        // AltGr characters (VkKeyScanW state bits Ctrl+Alt) need Ctrl+Alt held
        // unless the caller already holds them; dedup so Shift/AltGr never
        // double-press an already-held modifier.
        if needs_altgr {
            if !mods.contains(&VK_CONTROL) {
                mods.push(VK_CONTROL);
            }
            if !mods.contains(&VK_MENU) {
                mods.push(VK_MENU);
            }
        }
        if needs_shift && !mods.contains(&VK_SHIFT) {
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
            // Guard key-DOWN only; releases (release_last / Drop) call key_event
            // directly and are NEVER blocked by focus/foreground/abort checks.
            if input_aborted() {
                return Err("输入已中止（超时/取消），后续按键未发送".into());
            }
            verify_current_watch(None, false)?;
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

    /// Handle/window-backed formats that cannot be snapshotted byte-wise and
    /// faithfully reconstructed with `SetClipboardData`. If any is currently
    /// advertised by the non-empty clipboard (including CF_HDROP copied files
    /// and CF_BITMAP images), paste refuses to overwrite it at all.
    const UNSNAPSHOTABLE_FORMATS: [u32; 8] = [
        CF_BITMAP as u32,
        CF_METAFILEPICT as u32,
        CF_ENHMETAFILE as u32,
        CF_HDROP as u32,
        CF_OWNERDISPLAY as u32,
        CF_DSPBITMAP as u32,
        CF_DSPMETAFILEPICT as u32,
        CF_DSPENHMETAFILE as u32,
    ];

    #[cfg(test)]
    fn is_unsnapshotable_format(format: u32) -> bool {
        UNSNAPSHOTABLE_FORMATS.contains(&format)
    }

    fn unsupported_clipboard_format_present() -> Option<u32> {
        UNSNAPSHOTABLE_FORMATS
            .iter()
            .copied()
            .find(|&f| unsafe { IsClipboardFormatAvailable(f) != 0 })
    }

    /// RAII owner of an `OpenClipboard` session. Drop closes in every branch;
    /// no caller ever has to pair manual CloseClipboard with `?` returns.
    struct ClipboardOpenGuard;

    impl Drop for ClipboardOpenGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    fn open_clipboard() -> Result<ClipboardOpenGuard, String> {
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                Err("OpenClipboard failed".into())
            } else {
                Ok(ClipboardOpenGuard)
            }
        }
    }

    /// The user's clipboard content as it was before our pastes.
    #[derive(Clone)]
    struct ClipboardSnapshot {
        formats: Vec<(u32, Vec<u8>)>,
        /// Sequence number of OUR paste text currently sitting on the OS
        /// clipboard for which this user snapshot is owed. `None` before the
        /// paste write commits. Guards against reusing a stale pending slot
        /// after an external app (or a finished restore) changed the clipboard.
        last_write_seq: Option<u32>,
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
        #[cfg(test)]
        fn track(&mut self, save: impl FnOnce() -> ClipboardSnapshot) -> &ClipboardSnapshot {
            &self.slot.get_or_insert_with(|| (save(), 0)).0
        }

        /// Stamp the paste in flight as the one whose restorer may act — every
        /// later paste supersedes it. Returns the new ticket.
        #[cfg(test)]
        fn stamp(&mut self) -> u64 {
            self.tickets += 1;
            if let Some(slot) = self.slot.as_mut() {
                slot.1 = self.tickets;
            }
            self.tickets
        }

        /// Record a successfully written paste's user snapshot and its new OS
        /// clipboard sequence + ticket, replacing any older/stale slot.
        fn commit(&mut self, mut snapshot: ClipboardSnapshot, new_seq: u32) -> u64 {
            self.tickets += 1;
            snapshot.last_write_seq = Some(new_seq);
            self.slot = Some((snapshot, self.tickets));
            self.tickets
        }

        /// Reuse the pending user snapshot ONLY while the OS clipboard still
        /// has the exact sequence number of our last paste. If an external app
        /// copied new content meanwhile, returns None so the caller snapshots
        /// THAT new content instead of restoring a stale old snapshot.
        fn reusable_snapshot_for_seq(&self, observed_seq: u32) -> Option<ClipboardSnapshot> {
            self.slot.as_ref().and_then(|(snap, _)| {
                (snap.last_write_seq == Some(observed_seq)).then(|| snap.clone())
            })
        }

        /// Current pending snapshot without removing it. Restorers clone this
        /// BEFORE `OpenClipboard` so an `OpenClipboard` failure never loses the
        /// only copy of the user's content.
        fn peek(&self, ticket: u64) -> Option<ClipboardSnapshot> {
            self.slot
                .as_ref()
                .filter(|slot| slot.1 == ticket)
                .map(|slot| slot.0.clone())
        }

        /// Current pending snapshot regardless of ticket (test assertion helper).
        #[cfg(test)]
        fn current(&self) -> Option<ClipboardSnapshot> {
            self.slot.as_ref().map(|slot| slot.0.clone())
        }

        /// Complete `ticket` only if it is still the newest ticket. A newer
        /// paste's slot is never removed by an older worker.
        fn complete(&mut self, ticket: u64) -> bool {
            self.take(ticket).is_some()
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

    /// Process-wide serialization for the WHOLE overwrite -> Ctrl+V -> target
    /// read window, not merely `OpenClipboard`. Two concurrent CJK pastes used
    /// to interleave between SetClipboardData and Ctrl+V so A's keystroke read
    /// B's text. Lock order is strictly:
    ///   `PASTE_SERIAL` -> `OpenClipboard` -> `RESTORE_QUEUE`
    /// for paste; restore workers NEVER take `PASTE_SERIAL` and NEVER hold
    /// `RESTORE_QUEUE` across sleep, `OpenClipboard`, or any clipboard call.
    /// Hence no lock cycle (and no queue lock is held across a Sleep).
    static PASTE_SERIAL: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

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
    /// open, before it is emptied. Conservative on delayed-render failures:
    /// when a format advertises availability (`IsClipboardFormatAvailable`)
    /// but its bytes cannot be read/locked, REFUSE to overwrite rather than
    /// silently dropping that format from the restore list.
    fn save_clipboard() -> Result<ClipboardSnapshot, String> {
        let mut formats = Vec::new();
        for &f in SNAPSHOT_FORMATS.iter() {
            if unsafe { IsClipboardFormatAvailable(f) } == 0 {
                continue;
            }
            let bytes = read_clipboard_format(f).ok_or_else(|| {
                format!(
                    "剪贴板格式 {} 暂时无法读取（可能为延迟渲染），已拒绝覆盖剪贴板",
                    f
                )
            })?;
            formats.push((f, bytes));
        }
        Ok(ClipboardSnapshot {
            formats,
            last_write_seq: None,
        })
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

    /// Outcome of one restore attempt. `Busy` leaves the queue slot intact so
    /// a later retry (or the next paste) still owns the user's snapshot.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ClipboardRestoreStatus {
        Restored,
        SequenceChanged,
        Busy,
    }

    /// Pure sequence guard shared by BOTH checks in `restore_clipboard`:
    /// before `OpenClipboard` and again AFTER `OpenClipboard` succeeds. The
    /// post-open recheck closes the window in which the user copied something
    /// new between our first sequence read and acquiring the clipboard.
    fn sequence_is_unchanged(ours_seq: u32, observed_seq: u32) -> bool {
        ours_seq == observed_seq
    }

    /// Put the user's clipboard back — only while it still holds what OUR
    /// paste wrote (`ours_seq`). A different sequence number means the user
    /// (or another app) changed the clipboard since, and theirs wins. Never
    /// touches `RESTORE_QUEUE` or `PASTE_SERIAL`, so it can safely be called
    /// without any mutex held (and without holding a lock across `OpenClipboard`).
    fn restore_clipboard(snapshot: &ClipboardSnapshot, ours_seq: u32) -> ClipboardRestoreStatus {
        unsafe {
            if !sequence_is_unchanged(ours_seq, GetClipboardSequenceNumber()) {
                return ClipboardRestoreStatus::SequenceChanged;
            }
            let _clip = match open_clipboard() {
                Ok(c) => c,
                Err(_) => return ClipboardRestoreStatus::Busy,
            };
            // Re-check AFTER OpenClipboard: another writer may have changed
            // the clipboard while we were opening it.
            if !sequence_is_unchanged(ours_seq, GetClipboardSequenceNumber()) {
                return ClipboardRestoreStatus::SequenceChanged;
            }
            if EmptyClipboard() == 0 {
                return ClipboardRestoreStatus::Busy;
            }
            restore_clipboard_formats(snapshot);
            ClipboardRestoreStatus::Restored
        }
    }

    /// How long a paste's text stays on the clipboard before the displaced
    /// content is put back — and why it isn't immediate: the target app reads
    /// the clipboard only when it gets round to the Ctrl+V keystroke. A busy
    /// page can take a long moment to do that, and restoring sooner made it
    /// paste the USER'S old clipboard text (or nothing at all) instead of
    /// what was typed.
    const CLIPBOARD_RESTORE_DELAY_MS: u64 = 2_500;
    /// Fixed target-read window held under `PASTE_SERIAL` after Ctrl+V so no
    /// next paste can overwrite the clipboard while the target is still
    /// consuming this Ctrl+V (well inside `CLIPBOARD_RESTORE_DELAY_MS`).
    const PASTE_TARGET_READ_WINDOW_MS: u64 = 200;
    const CLIPBOARD_RESTORE_BUSY_RETRIES: u32 = 20;
    const CLIPBOARD_RESTORE_BUSY_RETRY_MS: u64 = 50;

    fn run_scheduled_clipboard_restore(ticket: u64, ours_seq: u32) {
        std::thread::sleep(Duration::from_millis(CLIPBOARD_RESTORE_DELAY_MS));
        for attempt in 0..=CLIPBOARD_RESTORE_BUSY_RETRIES {
            // Lock is scoped ONLY around memory lookup — dropped before any
            // sleep or clipboard API call.
            let snapshot = { RESTORE_QUEUE.lock().peek(ticket) };
            let Some(snapshot) = snapshot else {
                // Superseded by a newer paste, or already restored.
                return;
            };
            match restore_clipboard(&snapshot, ours_seq) {
                ClipboardRestoreStatus::Restored | ClipboardRestoreStatus::SequenceChanged => {
                    let mut queue = RESTORE_QUEUE.lock();
                    queue.complete(ticket);
                    return;
                }
                ClipboardRestoreStatus::Busy => {
                    if attempt < CLIPBOARD_RESTORE_BUSY_RETRIES {
                        std::thread::sleep(Duration::from_millis(CLIPBOARD_RESTORE_BUSY_RETRY_MS));
                    }
                    // After final failure leave the slot pending: clipboard
                    // still holds our paste, and a following paste reuses this
                    // snapshot instead of snapshotting our own paste text.
                }
            }
        }
    }

    type RestoreJob = Box<dyn FnOnce() + Send + 'static>;

    /// Put the clipboard back [`CLIPBOARD_RESTORE_DELAY_MS`] after paste
    /// `ticket` — unless a later paste has superseded that ticket by then.
    /// Returns Err when no restore thread could be scheduled; in that case the
    /// original snapshot is restored IMMEDIATELY and `paste_text` MUST return
    /// Err without sending Ctrl+V (never restore-then-paste into old content).
    fn schedule_clipboard_restore(ticket: u64, ours_seq: u32) -> Result<(), String> {
        schedule_clipboard_restore_with(ticket, ours_seq, |job| {
            std::thread::Builder::new()
                .name("xbr-clipboard-restore".into())
                .spawn(job)
                .map(drop)
        })
    }

    fn schedule_clipboard_restore_with(
        ticket: u64,
        ours_seq: u32,
        spawn: impl FnOnce(RestoreJob) -> std::io::Result<()>,
    ) -> Result<(), String> {
        let spawned = spawn(Box::new(move || {
            run_scheduled_clipboard_restore(ticket, ours_seq);
        }));
        if let Err(e) = spawned {
            let mut outcome = None;
            for attempt in 0..=CLIPBOARD_RESTORE_BUSY_RETRIES {
                let snapshot = { RESTORE_QUEUE.lock().peek(ticket) };
                let Some(snapshot) = snapshot else {
                    break;
                };
                match restore_clipboard(&snapshot, ours_seq) {
                    ClipboardRestoreStatus::Restored => {
                        let mut queue = RESTORE_QUEUE.lock();
                        queue.complete(ticket);
                        outcome = Some(ClipboardRestoreStatus::Restored);
                        break;
                    }
                    ClipboardRestoreStatus::SequenceChanged => {
                        let mut queue = RESTORE_QUEUE.lock();
                        queue.complete(ticket);
                        outcome = Some(ClipboardRestoreStatus::SequenceChanged);
                        break;
                    }
                    ClipboardRestoreStatus::Busy => {
                        if attempt < CLIPBOARD_RESTORE_BUSY_RETRIES {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                    }
                }
            }
            let detail = match outcome {
                Some(ClipboardRestoreStatus::Restored) => "已立即恢复原剪贴板",
                Some(ClipboardRestoreStatus::SequenceChanged) => {
                    "剪贴板已被外部更新，未覆盖外部内容"
                }
                _ => "原剪贴板暂被占用，已保留恢复快照且未继续发送按键",
            };
            return Err(format!(
                "无法安排剪贴板恢复（{e}），已中止粘贴且未发送 Ctrl+V：{detail}"
            ));
        }
        Ok(())
    }

    fn send_paste_keystroke() -> Result<(), String> {
        if input_aborted() {
            return Err("输入已中止（超时/取消），粘贴按键未发送".into());
        }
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

    /// Put a string on the clipboard and paste it (Ctrl+V). Used for
    /// characters/strings (CJK etc.) that have no virtual-key code.
    ///
    /// `PASTE_SERIAL` serializes save/write -> restore scheduling -> Ctrl+V ->
    /// `PASTE_TARGET_READ_WINDOW_MS` target read window. Concurrent pastes
    /// cannot overwrite the clipboard before the previous paste's Ctrl+V has
    /// been sent and given the target a fixed read window.
    fn paste_text(text: &str) -> Result<(), String> {
        let _serial = PASTE_SERIAL.lock();
        if input_aborted() {
            return Err("输入已中止（超时/取消），已取消剪贴板粘贴".into());
        }
        verify_current_watch(None, false)?;
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let (ticket, ours_seq) = {
            let _clip = open_clipboard()?;
            unsafe {
                if let Some(f) = unsupported_clipboard_format_present() {
                    return Err(format!(
                        "剪贴板包含暂不支持安全快照恢复的格式（{}，如复制文件/位图），已拒绝覆盖",
                        f
                    ));
                }

                // Hold RESTORE_QUEUE only for memory bookkeeping + snapshot
                // bytes while clipboard is open (no Sleep, no restore worker
                // calls clipboard APIs while holding RESTORE_QUEUE). Mutate
                // the queue slot ONLY after SetClipboardData succeeds, so a
                // failed write never leaves a stale synthetic slot behind.
                let mut queue = RESTORE_QUEUE.lock();
                let before_seq = GetClipboardSequenceNumber();
                let pending = queue.reusable_snapshot_for_seq(before_seq);
                let snapshot = match pending {
                    Some(s) => s,
                    None => save_clipboard()?,
                };

                let size = (utf16.len() + 1) * 2;
                let h = GlobalAlloc(GMEM_MOVEABLE, size);
                if h.is_null() {
                    return Err("GlobalAlloc failed".into());
                }
                let dst = GlobalLock(h) as *mut u16;
                if dst.is_null() {
                    let _ = GlobalFree(h);
                    return Err("GlobalLock failed".into());
                }
                for (i, u) in utf16.iter().enumerate() {
                    *dst.add(i) = *u;
                }
                *dst.add(utf16.len()) = 0; // NUL terminator
                let _ = GlobalUnlock(h);

                if EmptyClipboard() == 0 {
                    let _ = GlobalFree(h);
                    return Err("EmptyClipboard failed，已拒绝覆盖剪贴板".into());
                }
                if SetClipboardData(CF_UNICODETEXT.into(), h).is_null() {
                    let _ = GlobalFree(h);
                    // EmptyClipboard succeeded: clipboard is already open and
                    // ours, so put the displaced snapshot straight back.
                    restore_clipboard_formats(&snapshot);
                    return Err("SetClipboardData failed".into());
                }
                // Still inside our exclusive OpenClipboard session: this is
                // the exact sequence number of the paste text just written.
                let seq = GetClipboardSequenceNumber();
                let ticket = queue.commit(snapshot, seq);
                (ticket, seq)
            }
            // `queue` (unsafe block) drops before `_clip` (outer block), so
            // RESTORE_QUEUE is released before CloseClipboard.
        };
        // Restore MUST be scheduled before any key goes out. If scheduling
        // fails it has already synchronously attempted to restore the original
        // clipboard; return Err and NEVER send Ctrl+V afterwards.
        schedule_clipboard_restore(ticket, ours_seq)?;
        let key_result = send_paste_keystroke();
        // Hold PASTE_SERIAL through a fixed target-read window even if the key
        // release reported an error (a Ctrl+V may already have gone out).
        pause(PASTE_TARGET_READ_WINDOW_MS);
        key_result
    }

    /// Map a key name (or single character, case preserved) to a Windows
    /// virtual-key code. Kept for tests that only need the VK.
    #[cfg(test)]
    fn vk_of_key(key: &str) -> Option<u16> {
        vk_and_mods_of_key(key).map(|(vk, _, _)| vk)
    }

    /// Map a key name (or single character) to `(virtual_key, needs_shift,
    /// needs_altgr)`. Named keys / letters / digits / `-`/`_`/`+`/`=` use the
    /// pure mapping (so `"A"` needs Shift and `"_"` maps to Shift+OEM_MINUS
    /// regardless of layout); remaining punctuation resolves through
    /// `VkKeyScanW`, reading BOTH the low-byte VK and the high-byte shift state
    /// (Shift bit0, AltGr Ctrl+Alt bits 1|2) instead of discarding it.
    fn vk_and_mods_of_key(key: &str) -> Option<(u16, bool, bool)> {
        if let Some((vk, shift)) = super::vk_of_key_pure(key) {
            return Some((vk, shift, false));
        }
        let trimmed = key.trim();
        let mut chars = trimmed.chars();
        let ch = chars.next()?;
        if chars.next().is_some() {
            return None;
        }
        let code = u16::try_from(ch as u32).ok()?;
        let scanned = unsafe { VkKeyScanW(code) };
        super::decode_vk_key_scan(scanned)
    }

    #[cfg(test)]
    mod clipboard_tests {
        use super::*;

        fn snap(tag: &str) -> ClipboardSnapshot {
            ClipboardSnapshot {
                formats: vec![(13, tag.as_bytes().to_vec())],
                last_write_seq: None,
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

        #[test]
        fn copied_files_and_bitmap_handle_formats_are_refused_before_overwrite() {
            for f in [
                CF_HDROP as u32,
                CF_BITMAP as u32,
                CF_METAFILEPICT as u32,
                CF_ENHMETAFILE as u32,
                CF_OWNERDISPLAY as u32,
            ] {
                assert!(
                    is_unsnapshotable_format(f),
                    "handle/owner format {f} must not be overwritten"
                );
            }
            for f in [CF_UNICODETEXT as u32, CF_DIB as u32, CF_DIBV5 as u32] {
                assert!(
                    !is_unsnapshotable_format(f),
                    "memory format {f} is snapshotted"
                );
            }
        }

        #[test]
        fn restore_queue_peek_and_complete_never_drop_superseded_ownership() {
            let mut q = RestoreQueue {
                slot: None,
                tickets: 0,
            };
            let t1 = q.commit(snap("user-original"), 101);
            assert_eq!(text_of(&q.peek(t1).unwrap()), "user-original");
            // Second paste while clipboard sequence is still our first paste
            // (101) reuses the FIRST user snapshot, then stamps new seq 102.
            let second_snapshot = q
                .reusable_snapshot_for_seq(101)
                .expect("our own sequence still on clipboard -> reuse user snapshot");
            let t2 = q.commit(second_snapshot, 102);
            assert_ne!(t1, t2);
            assert!(q.peek(t1).is_none(), "t1 superseded by t2");
            assert!(!q.complete(t1), "stale worker cannot complete newer ticket");
            assert_eq!(
                text_of(&q.peek(t2).unwrap()),
                "user-original",
                "t2 still owes the FIRST user snapshot"
            );
            assert!(q.complete(t2));
            assert!(q.current().is_none(), "completed restore clears the slot");
        }

        #[test]
        fn pending_snapshot_is_not_reused_after_external_clipboard_change() {
            let mut q = RestoreQueue {
                slot: None,
                tickets: 0,
            };
            let t1 = q.commit(snap("old-user-A"), 500);
            // Our paste A still owns sequence 500 -> consecutive paste reuses.
            assert_eq!(
                text_of(&q.reusable_snapshot_for_seq(500).unwrap()),
                "old-user-A"
            );
            // External app copied "user-B" (sequence 501): stale pending slot
            // must NOT be reused (and new commit replaces it and bumps ticket).
            assert!(q.reusable_snapshot_for_seq(501).is_none());
            let fresh_snapshot = q
                .reusable_snapshot_for_seq(501)
                .unwrap_or_else(|| snap("fresh-user-B"));
            let t2 = q.commit(fresh_snapshot, 502);
            assert_ne!(t1, t2);
            assert!(q.peek(t1).is_none());
            assert_eq!(text_of(&q.peek(t2).unwrap()), "fresh-user-B");
            assert_eq!(
                text_of(&q.reusable_snapshot_for_seq(502).unwrap()),
                "fresh-user-B"
            );
            assert!(q.complete(t2));
        }

        #[test]
        fn sequence_guard_rechecks_both_before_and_after_open_clipboard() {
            let ours = 7_654_321u32;
            // Both the pre-open read and the post-open read must equal ours_seq.
            assert!(sequence_is_unchanged(ours, ours));
            assert!(!sequence_is_unchanged(ours, ours + 1));
            // Simulate: before OpenClipboard seq matched; while opening, the
            // user copied a file -> after-open sequence differs, so NO restore.
            let before_open = ours;
            let after_open = ours.wrapping_add(1);
            let allow_after_open =
                sequence_is_unchanged(ours, before_open) && sequence_is_unchanged(ours, after_open);
            assert!(!allow_after_open);
        }

        #[test]
        fn restore_thread_spawn_failure_aborts_before_ctrl_v() {
            // Real spawn-failure branch with an injected `io::Error`. Use a
            // guaranteed non-current sequence number so restore_clipboard
            // refuses without touching the real OS clipboard in unit tests.
            let (ticket, foreign_seq) = {
                let current = unsafe { GetClipboardSequenceNumber() };
                let mut queue = RESTORE_QUEUE.lock();
                let ticket = queue.commit(snap("unit-test-original"), current);
                (ticket, current.wrapping_add(1))
            };
            let err = schedule_clipboard_restore_with(ticket, foreign_seq, |_| {
                Err(std::io::Error::other("injected thread spawn failure"))
            })
            .unwrap_err();
            assert!(err.contains("未发送 Ctrl+V"), "{err}");
            assert!(err.contains("injected thread spawn failure"), "{err}");
            assert!(
                RESTORE_QUEUE.lock().peek(ticket).is_none(),
                "foreign sequence cleaned up without overwriting clipboard"
            );
            const {
                assert!(
                    PASTE_TARGET_READ_WINDOW_MS > 0
                        && PASTE_TARGET_READ_WINDOW_MS < CLIPBOARD_RESTORE_DELAY_MS,
                    "serial read window stays inside deferred restore delay"
                )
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

        #[test]
        fn aborted_sequence_stops_before_next_key_down_and_releases_held_mods() {
            let _rec = Recorder::new(&[]);
            let seq = InputSeq::new();
            let result = run_with_seq(&seq, || {
                let mut held = HeldMods::default();
                held.press(VK_CONTROL)?;
                seq.abort();
                let main_result = held.press('a' as u16);
                // Release paths never check abort: modifiers already down are
                // always let go on the abort path.
                held.release_all()?;
                main_result.map(|_| ())
            });
            assert!(result.is_err());
            assert_eq!(
                Recorder::delivered(),
                vec![(VK_CONTROL, false), (VK_CONTROL, true)],
                "no key-down may be injected after seq.abort(), and Ctrl is released"
            );

            // A sequence aborted before press_key starts sends nothing at all.
            let pre_aborted = InputSeq::new();
            pre_aborted.abort();
            assert!(run_with_seq(&pre_aborted, || press_key("ctrl+a")).is_err());
            assert_eq!(
                Recorder::delivered(),
                vec![(VK_CONTROL, false), (VK_CONTROL, true)]
            );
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

        #[test]
        fn press_key_sends_shift_for_uppercase_and_symbols_once() {
            // Uppercase "A": Shift + VK_A without losing case.
            {
                let _rec = Recorder::new(&[]);
                assert!(press_key("A").is_ok());
                assert_eq!(
                    Recorder::delivered(),
                    vec![
                        (VK_SHIFT, false),
                        (0x41, false),
                        (0x41, true),
                        (VK_SHIFT, true)
                    ]
                );
            }

            // "_" → VK_OEM_MINUS (0xBD) WITH Shift.
            {
                let _rec = Recorder::new(&[]);
                assert!(press_key("_").is_ok());
                assert_eq!(
                    Recorder::delivered(),
                    vec![
                        (VK_SHIFT, false),
                        (0xBD, false),
                        (0xBD, true),
                        (VK_SHIFT, true)
                    ]
                );
            }

            // "-" → VK_OEM_MINUS without Shift.
            {
                let _rec = Recorder::new(&[]);
                assert!(press_key("-").is_ok());
                assert_eq!(Recorder::delivered(), vec![(0xBD, false), (0xBD, true)]);
            }

            // Shift already in chord modifiers: dedup, press Shift only once.
            {
                let _rec = Recorder::new(&[]);
                assert!(press_key("shift+A").is_ok());
                assert_eq!(
                    Recorder::delivered(),
                    vec![
                        (VK_SHIFT, false),
                        (0x41, false),
                        (0x41, true),
                        (VK_SHIFT, true)
                    ]
                );
            }

            // Plus key chord "ctrl++" still presses Ctrl + Shift + OEM_PLUS.
            {
                let _rec = Recorder::new(&[]);
                assert!(press_key("ctrl++").is_ok());
                assert_eq!(
                    Recorder::delivered(),
                    vec![
                        (VK_CONTROL, false),
                        (VK_SHIFT, false),
                        (0xBB, false),
                        (0xBB, true),
                        (VK_SHIFT, true),
                        (VK_CONTROL, true)
                    ]
                );
            }
        }

        #[test]
        fn named_keys_still_resolve() {
            assert_eq!(vk_of_key("enter"), Some(0x0D));
            assert_eq!(vk_of_key("Escape"), Some(0x1B));
            assert_eq!(vk_of_key("ArrowUp"), Some(0x26));
            assert_eq!(vk_of_key("f1"), Some(0x70));
            assert_eq!(vk_of_key("F12"), Some(0x7B));
            assert_eq!(vk_of_key("shift"), Some(VK_SHIFT));
            assert_eq!(vk_of_key("ctrl"), Some(VK_CONTROL));
            assert_eq!(vk_of_key("alt"), Some(VK_MENU));
        }

        #[test]
        fn punctuation_uses_vk_key_scan_high_byte() {
            // Compare against direct VkKeyScanW on this machine's layout so
            // the test never assumes a US layout.
            for ch in [':', '?', '!'] {
                let scanned = unsafe { VkKeyScanW(ch as u16) };
                assert_ne!(scanned, -1);
                let (vk, shift, altgr) = vk_and_mods_of_key(&ch.to_string()).unwrap();
                let s = scanned as u16;
                let expected_vk = s & 0xFF;
                let expected_shift = (s >> 8) & 1 != 0;
                let expected_altgr = (s >> 8) & 6 == 6;
                assert_eq!(vk, expected_vk);
                assert_eq!(shift, expected_shift);
                assert_eq!(altgr, expected_altgr);
            }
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

/// Run one blocking real-input step on the blocking pool.
///
/// The Win32 helpers sleep between events (`pause`, plus `ensure_foreground`'s
/// two 50ms probes), so calling them straight from an async fn parked a tokio
/// worker for the whole sequence — every real click cost a worker ~150–250ms,
/// and that worker is shared with the MCP server, timers and other commands.
struct InputSeqAbortGuard(InputSeq);

impl Drop for InputSeqAbortGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) async fn blocking_input<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    blocking_input_with_seq(InputSeq::new(), f).await
}

/// [`blocking_input`] with an explicit sequence token. Dropping the returned
/// future (timeout / Stop `select!`) aborts the token before dropping the
/// `spawn_blocking` JoinHandle, so the detached blocking thread stops at its
/// next mouse/key boundary instead of continuing to inject OS input.
pub(crate) async fn blocking_input_with_seq<T: Send + 'static>(
    seq: InputSeq,
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let _abort_guard = InputSeqAbortGuard(seq.clone());
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(windows)]
        let _watch_scope = windows_impl::WatchScope::new();
        run_with_seq(&seq, f)
    })
    .await
    .map_err(|e| format!("输入任务失败: {}", e))?
}

/// The foreground real-input wrappers run [`ensure_foreground`] INSIDE the same
/// blocking step as the input itself. Each also holds an abort-on-drop guard
/// for its sequence token: a caller that wraps the future in `timeout` or
/// `tokio::select!` aborts the detached OS-input thread merely by dropping the
/// wrapper future.
pub(crate) async fn press_key_with_foreground(wv: Webview, key: String) -> Result<(), String> {
    press_key_with_foreground_cancellable(InputSeq::new(), wv, key).await
}

/// Cancellable [`press_key_with_foreground`]: callers pass the same `InputSeq`
/// handle to their timeout/cancel branch (and abort it on error) so the
/// blocking keystroke loop observes Stop directly.
pub(crate) async fn press_key_with_foreground_cancellable(
    seq: InputSeq,
    wv: Webview,
    key: String,
) -> Result<(), String> {
    let _abort_guard = InputSeqAbortGuard(seq.clone());
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(windows)]
        let _watch_scope = windows_impl::WatchScope::new();
        run_with_seq(&seq, || {
            ensure_foreground(&wv)?;
            press_key(&key)
        })
    })
    .await
    .map_err(|e| format!("输入任务失败: {}", e))?
}

pub(crate) async fn type_text_with_foreground(
    seq: InputSeq,
    wv: Webview,
    text: String,
) -> Result<(), String> {
    let _abort_guard = InputSeqAbortGuard(seq.clone());
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(windows)]
        let _watch_scope = windows_impl::WatchScope::new();
        run_with_seq(&seq, || {
            ensure_foreground(&wv)?;
            type_text(&text)
        })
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
    let _abort_guard = InputSeqAbortGuard(seq.clone());
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(windows)]
        let _watch_scope = windows_impl::WatchScope::new();
        run_with_seq(&seq, || {
            ensure_foreground(&wv)?;
            mouse_drag(x1, y1, x2, y2, steps)
        })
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

    #[test]
    fn dropping_wrapper_abort_guard_aborts_its_sequence() {
        let seq = InputSeq::new();
        {
            let _guard = InputSeqAbortGuard(seq.clone());
            assert!(!seq.aborted(), "live wrapper has not aborted its sequence");
        }
        assert!(
            seq.aborted(),
            "dropping wrapper future (timeout/select) aborts blocking seq"
        );
    }
}

#[cfg(test)]
mod coord_hardening_tests {
    use super::*;

    #[test]
    fn dpr_cross_check_rejects_spoofed_and_mismatched_values() {
        assert_eq!(validate_metrics_dpr(2.0, 2.0, Some(1.0)).unwrap(), 2.0);
        assert!(validate_metrics_dpr(3.0, 1.5, Some(2.0)).is_ok());
        for bad in [0.0, 0.1, 0.24, 8.01, 16.0, 1e308, f64::NAN, f64::INFINITY] {
            assert!(
                validate_metrics_dpr(bad, 1.0, Some(1.0)).is_err(),
                "dpr {} must fail",
                bad
            );
        }
        // Native dpr disagrees with engine scale_factor / zoom mirror.
        assert!(validate_metrics_dpr(1.0, 2.0, Some(1.0)).is_err());
        assert!(validate_metrics_dpr(4.0, 1.0, Some(1.0)).is_err());
        assert!(validate_metrics_dpr(2.0, 0.0, None).is_err());
    }

    #[test]
    fn viewport_bounds_have_zero_edge_slop_and_strict_upper_bound() {
        assert!(viewport_contains_point(0.0, 0.0, 100.0, 100.0));
        assert!(viewport_contains_point(99.999, 99.999, 100.0, 100.0));
        assert!(!viewport_contains_point(-0.0001, 50.0, 100.0, 100.0));
        assert!(!viewport_contains_point(50.0, -0.0001, 100.0, 100.0));
        assert!(!viewport_contains_point(100.0, 50.0, 100.0, 100.0));
        assert!(!viewport_contains_point(50.0, 100.0, 100.0, 100.0));
        assert!(!viewport_contains_point(f64::NAN, 1.0, 100.0, 100.0));
        assert!(!viewport_contains_point(1.0, f64::INFINITY, 100.0, 100.0));
    }

    #[test]
    fn screen_coordinate_math_uses_checked_i64_addition() {
        assert_eq!(checked_screen_coord(100, 20.0, 30.0).unwrap(), 150);
        assert_eq!(checked_screen_coord(100, -20.0, -30.0).unwrap(), 50);
        assert!(checked_screen_coord(i32::MAX - 5, 100.0, 0.0).is_err());
        assert!(checked_screen_coord(i32::MIN + 5, -100.0, 0.0).is_err());
        assert!(checked_screen_coord(0, 1e100, 0.0).is_err());
        assert!(checked_screen_coord(0, f64::INFINITY, 0.0).is_err());
        assert!(checked_screen_coord(0, 1e308, 1e308).is_err());
    }

    #[test]
    fn physical_rect_cross_check_rejects_points_outside_webview() {
        let r = (10.0, 20.0, 200.0, 100.0);
        assert!(screen_point_in_physical_rect(110, 70, (100, 50), r).unwrap());
        assert!(!screen_point_in_physical_rect(109, 70, (100, 50), r).unwrap());
        assert!(!screen_point_in_physical_rect(311, 70, (100, 50), r).unwrap());
        assert!(
            screen_point_in_physical_rect(0, 0, (i32::MAX - 2, 0), (1e30, 0.0, 10.0, 10.0))
                .is_err()
        );
    }
}

#[cfg(test)]
mod chord_and_drag_tests {
    use super::*;

    #[test]
    fn key_press_is_blocked_matches_press_key_whitespace_and_aliases() {
        for blocked in [
            "alt+f4",
            "alt+\tf4",
            "alt+\nf4",
            "alt+\u{A0}f4",
            "ALT + F4",
            "ctrl+w",
            "ctrl+\nw",
            "ctrl+\tw",
            "ctrl + w",
            "control+w",
            "shift+ctrl+w",
            "shift+control+w",
            "ctrl+shift+w",
            "ctrl+esc",
            "ctrl + esc",
            "ctrl+\tesc",
            "ctrl+\u{A0}escape",
            "ctrl+escape",
            "ctrl+shift+esc",
            "ctrl+shift+escape",
            "shift+control+escape",
            "alt+tab",
            "ALT + TAB",
            "alt+\tTab",
            "alt+esc",
            "alt+escape",
            "alt+\nescape",
            "ALT + ESC",
            "shift+alt+tab",
            "alt+shift+tab",
            "alt+shift+esc",
            "shift+alt+escape",
            "alt+f04",
            "win+r",
            "win+\tr",
            "cmd+r",
            "meta+r",
            "meta+enter",
            "win",
            "meta",
            "cmd",
        ] {
            assert!(key_press_is_blocked(blocked), "{blocked:?} must be blocked");
        }

        for allowed in [
            "ctrl+a",
            "Enter",
            "enter",
            "escape",
            "esc",
            "w",
            "f4",
            "alt",
            "shift+tab",
            "shift+w",
            "shift+esc",
            "ctrl+s",
            "+",
            "ctrl++",
            "-",
        ] {
            assert!(
                !key_press_is_blocked(allowed),
                "{allowed:?} must NOT be blocked"
            );
        }
    }

    #[test]
    fn chord_normalizer_and_press_parser_agree() {
        assert_eq!(
            normalized_chord(" Shift + Control + W "),
            (vec!["ctrl", "shift"], "w".to_string())
        );
        assert_eq!(normalized_chord("cmd+r"), (vec!["meta"], "r".to_string()));
        // Plus key handling: literal "+" and "ctrl++" keep "+" as main key.
        assert_eq!(split_chord("+"), (vec![], "+".to_string()));
        assert_eq!(split_chord("ctrl++"), (vec!["ctrl"], "+".to_string()));
        assert_eq!(normalized_chord("ctrl++"), (vec!["ctrl"], "+".to_string()));
        assert_eq!(split_chord("ctrl+-"), (vec!["ctrl"], "-".to_string()));
        // Case preserved for execution, lowercased only in normalized_chord.
        assert_eq!(split_chord("ctrl+A"), (vec!["ctrl"], "A".to_string()));
        assert_eq!(split_chord("control + a"), (vec!["ctrl"], "a".to_string()));
        // Bare named modifiers remain main keys.
        assert_eq!(split_chord("shift"), (vec![], "shift".to_string()));
    }

    #[test]
    fn pure_key_mapping_preserves_shift_case_and_minus_underscore() {
        assert_eq!(vk_of_key_pure("A"), Some((0x41, true)));
        assert_eq!(vk_of_key_pure("a"), Some((0x41, false)));
        assert_eq!(vk_of_key_pure("Z"), Some((0x5A, true)));
        assert_eq!(vk_of_key_pure("_"), Some((0xBD, true)));
        assert_eq!(vk_of_key_pure("-"), Some((0xBD, false)));
        assert_eq!(vk_of_key_pure("+"), Some((0xBB, true)));
        assert_eq!(vk_of_key_pure("5"), Some((0x35, false)));
        assert_eq!(vk_of_key_pure("Enter"), Some((0x0D, false)));
        assert_eq!(vk_of_key_pure("arrowleft"), Some((0x25, false)));
        assert_eq!(vk_of_key_pure("F12"), Some((0x7B, false)));
        // Non-explicit punctuation defers to layout-aware VkKeyScanW.
        assert_eq!(vk_of_key_pure(":"), None);
    }

    #[test]
    fn vk_key_scan_decoder_extracts_shift_and_altgr() {
        // Low byte 0x3B (';'), high byte 0x01 (Shift).
        assert_eq!(decode_vk_key_scan(0x013B), Some((0x3B, true, false)));
        // High byte 0x06 (Ctrl|Alt = AltGr).
        assert_eq!(decode_vk_key_scan(0x060E), Some((0x0E, false, true)));
        // High byte 0x07 (Shift|Ctrl|Alt).
        assert_eq!(decode_vk_key_scan(0x0745), Some((0x45, true, true)));
        assert_eq!(decode_vk_key_scan(-1), None);
    }

    #[test]
    fn drag_paths_and_preapproach_stay_inside_page_rect() {
        // Page WebView screen rect just below address bar (y=90), near left edge.
        let rect = (100, 90, 1300, 900);
        // Pre-approach from (x1+24, y1-18) where y1 is near the top edge (92):
        // unclamped start y = 74 would be ABOVE the viewport on browser chrome.
        let pre = human_path(120 + 24, 92 - 18, 120, 92, 5);
        assert!(
            pre.iter().any(|&(_, y)| y < rect.1),
            "test exercises out-of-rect point"
        );
        for (px, py) in clamp_path_to_rect(&pre, rect, 2) {
            assert!(
                (102..=1297).contains(&px) && (92..=897).contains(&py),
                "({px},{py}) outside"
            );
        }

        // Horizontal drag 1px from the top edge: Bezier bend must stay inside.
        for _ in 0..50 {
            let curve = human_path(102, 92, 1290, 92, 30);
            let clamped = clamp_path_to_rect(&curve, rect, 2);
            for &(px, py) in &clamped {
                assert!((102..=1297).contains(&px) && (92..=897).contains(&py));
                assert!(screen_point_in_physical_rect(
                    px,
                    py,
                    (0, 0),
                    (
                        rect.0 as f64,
                        rect.1 as f64,
                        (rect.2 - rect.0) as f64,
                        (rect.3 - rect.1) as f64
                    )
                )
                .unwrap());
            }
        }

        // Single clamp point & degenerate rect sanity (no panic, no overflow).
        assert_eq!(clamp_point_to_rect(-100, 9999, rect, 2), (102, 897));
        assert_eq!(clamp_point_to_rect(0, 0, (10, 10, 11, 11), 50), (10, 10));
        assert_eq!(
            clamp_point_to_rect(
                i32::MIN,
                i32::MAX,
                (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
                2
            ),
            (i32::MIN + 2, i32::MAX - 3)
        );
    }
}
