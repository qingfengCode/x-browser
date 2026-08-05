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
    pub(crate) fn ensure_foreground(_wv: &Webview) {}
    pub(crate) fn mouse_move_to(_x: i32, _y: i32) -> Result<(), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) fn mouse_click_at(_x: i32, _y: i32, _button: &str) -> Result<(), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) fn mouse_wheel_at(_x: i32, _y: i32, _dy: i32) -> Result<(), String> {
        Err("仿人操作模式仅支持 Windows".into())
    }
    pub(crate) fn mouse_drag(
        _x1: i32, _y1: i32, _x2: i32, _y2: i32, _steps: i32,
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
    use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, SendInput, KEYBDINPUT, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MOUSEINPUT,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, VK_CONTROL, VK_MENU,
        VK_SHIFT, VkKeyScanW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetCursorPos, SetForegroundWindow};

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
        let metrics = eval_webview(
            wv,
            "JSON.stringify({sx: Math.round(window.scrollX||0), sy: Math.round(window.scrollY||0), dpr: window.devicePixelRatio||1})",
        )
        .await?;
        // eval results that are JSON.stringify'd strings come back double-encoded
        // (the JS string itself is JSON-encoded); unwrap one level.
        let m = match metrics {
            serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(&s)
                .unwrap_or(serde_json::Value::Null),
            other => other,
        };
        let m = m
            .as_object()
            .ok_or_else(|| "metrics parse failed".to_string())?;
        let sx = m.get("sx").and_then(|v| v.as_i64()).unwrap_or(0) as f64;
        let sy = m.get("sy").and_then(|v| v.as_i64()).unwrap_or(0) as f64;
        let dpr = m.get("dpr").and_then(|v| v.as_f64()).unwrap_or(1.0).max(0.25);

        // The webview's effective position inside the window client area
        // (logical px) — the content rect, or the letterboxed viewport when a
        // resize_viewport override is active. The page dpr applies to it too:
        // offsets and page coordinates are both in the same CSS-px space.
        let rect = state
            .webview_rect(tab_id)
            .unwrap_or_else(|_| state.content_rect());

        let window = wv.window();
        let hwnd = window.hwnd().map_err(|e| e.to_string())?;
        let hwnd = hwnd.0 as HWND;
        let mut origin = POINT { x: 0, y: 0 };
        unsafe {
            let _ = ClientToScreen(hwnd, &mut origin);
        }
        Ok((
            origin.x + ((rect.x + x - sx) * dpr).round() as i32,
            origin.y + ((rect.y + y - sy) * dpr).round() as i32,
        ))
    }

    /// Bring the tab's window to the foreground so real input lands in it.
    pub(crate) fn ensure_foreground(wv: &Webview) {
        if let Ok(hwnd) = wv.window().hwnd() {
            unsafe {
                let _ = SetForegroundWindow(hwnd.0 as HWND);
            }
        }
    }

    /// Move the real system cursor to absolute screen coordinates.
    pub(crate) fn mouse_move_to(x: i32, y: i32) -> Result<(), String> {
        let ok = unsafe { SetCursorPos(x, y) };
        if ok == 0 {
            let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(format!("SetCursorPos({},{}) failed: win32 error {}", x, y, err));
        }
        pause(20);
        Ok(())
    }

    /// Click at screen coordinates with the real cursor.
    pub(crate) fn mouse_click_at(x: i32, y: i32, button: &str) -> Result<(), String> {
        mouse_move_to(x, y)?;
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

    /// Real drag: press the left button at (x1, y1), move through `steps`
    /// intermediate positions to (x2, y2), release. Used for sliders,
    /// drag-and-drop, and canvas drawing.
    pub(crate) fn mouse_drag(x1: i32, y1: i32, x2: i32, y2: i32, steps: i32) -> Result<(), String> {
        mouse_move_to(x1, y1)?;
        pause(30);
        send_mouse(MOUSEEVENTF_LEFTDOWN, 0)?;
        let steps = steps.clamp(2, 50);
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let x = x1 + ((x2 - x1) as f32 * t) as i32;
            let y = y1 + ((y2 - y1) as f32 * t) as i32;
            if unsafe { SetCursorPos(x, y) } == 0 {
                let _ = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            }
            pause(10);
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
            let scanned = unsafe { VkKeyScanW(ch as u16) };
            if scanned == -1 {
                paste_buf.push(ch);
            } else {
                flush_paste_buf(&mut paste_buf)?;
                let vk = (scanned & 0xFF) as u16;
                let needs_shift = (scanned >> 8) & 0xFF != 0;
                if needs_shift {
                    key_event(VK_SHIFT, false);
                    pause(10);
                }
                key_event(vk, false);
                pause(30);
                key_event(vk, true);
                pause(10);
                if needs_shift {
                    key_event(VK_SHIFT, true);
                }
                pause(10);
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
    /// ("Enter", "a") and combos ("ctrl+shift+i", "alt+f4", "ctrl+a").
    pub(crate) fn press_key(key: &str) -> Result<(), String> {
        let parts: Vec<&str> = key
            .split(|c| c == '+' || c == '-')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            return Err("empty key".into());
        }
        // Modifier keys pressed first (in order) and released in reverse.
        let mut mods: Vec<u16> = Vec::new();
        let mut main: Option<u16> = None;
        for p in &parts {
            match p.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mods.push(VK_CONTROL),
                "shift" => mods.push(VK_SHIFT),
                "alt" => mods.push(VK_MENU),
                "meta" | "win" | "cmd" => mods.push(0x5B), // VK_LWIN
                other => {
                    if main.is_some() {
                        return Err(format!("无法识别的按键组合: {}", key));
                    }
                    let vk = vk_of_key(other)
                        .ok_or_else(|| format!("无法识别的按键: {}", other))?;
                    main = Some(vk);
                }
            }
        }
        let main = main.ok_or_else(|| format!("无法识别的按键（只有修饰键）: {}", key))?;
        for &m in &mods {
            key_event(m, false);
            pause(15);
        }
        key_event(main, false);
        pause(40);
        key_event(main, true);
        for &m in mods.iter().rev() {
            key_event(m, true);
            pause(15);
        }
        Ok(())
    }

    fn key_event(vk: u16, up: bool) {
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
        let _ = send_inputs(&[input]);
    }

    fn send_inputs(inputs: &[windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT]) -> Result<(), String> {
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT>() as i32,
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
            if !dst.is_null() {
                for (i, u) in utf16.iter().enumerate() {
                    *dst.add(i) = *u;
                }
                *dst.add(utf16.len()) = 0; // NUL terminator
                let _ = GlobalUnlock(h);
            }
            let _ = EmptyClipboard();
            if SetClipboardData(CF_UNICODETEXT.into(), h).is_null() {
                let _ = GlobalFree(h);
                let _ = CloseClipboard();
                return Err("SetClipboardData failed".into());
            }
            let _ = CloseClipboard();
        }
        // Ctrl+V
        key_event(VK_CONTROL, false);
        pause(20);
        key_event('V' as u16, false);
        pause(30);
        key_event('V' as u16, true);
        pause(20);
        key_event(VK_CONTROL, true);
        pause(20);
        Ok(())
    }

    /// Map a key name (or single character) to a Windows virtual-key code.
    fn vk_of_key(key: &str) -> Option<u16> {
        let k = key.trim().to_ascii_lowercase();
        let named = match k.as_str() {
            "enter" | "return" => Some(0x0D),            // VK_RETURN
            "escape" | "esc" => Some(0x1B),              // VK_ESCAPE
            "tab" => Some(0x09),                         // VK_TAB
            "backspace" => Some(0x08),                   // VK_BACK
            "delete" | "del" => Some(0x2E),              // VK_DELETE
            "insert" => Some(0x2D),                      // VK_INSERT
            "home" => Some(0x24),                        // VK_HOME
            "end" => Some(0x23),                         // VK_END
            "pageup" | "pgup" => Some(0x21),             // VK_PRIOR
            "pagedown" | "pgdn" => Some(0x22),           // VK_NEXT
            "up" | "arrowup" => Some(0x26),              // VK_UP
            "down" | "arrowdown" => Some(0x28),          // VK_DOWN
            "left" | "arrowleft" => Some(0x25),          // VK_LEFT
            "right" | "arrowright" => Some(0x27),        // VK_RIGHT
            "space" | " " => Some(0x20),                 // VK_SPACE
            "shift" => Some(0x10),                       // VK_SHIFT
            "control" | "ctrl" => Some(0x11),            // VK_CONTROL
            "alt" => Some(0x12),                         // VK_MENU
            "capslock" | "caps" => Some(0x14),           // VK_CAPITAL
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
