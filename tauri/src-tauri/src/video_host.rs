//! Native child window that mpv can render into (Windows `--wid`).
//!
//! Keeping mpv in a child HWND gives the user one top-level BrushLLM Player
//! window: the WebView owns the chrome and the child HWND owns the video
//! rectangle. Non-Windows builds keep a no-op implementation so the shared
//! command surface still compiles.

/// Picture-in-picture interaction. While PiP is active, ONLY presses that land
/// on the video picture are forwarded to the top-level window as *non-client*
/// presses, so Windows runs its own modal move / resize loop: cursor-synced and
/// guaranteed to end on release. A press near the picture edge becomes HTLEFT /
/// HTRIGHT / … (resize); anywhere else becomes HTCAPTION (move). Everything
/// else — the control bar, the title bar buttons, every tool button — is left
/// completely alone, so all controls work with a normal single click exactly
/// as they do in the normal player. Outside PiP nothing here changes.
#[cfg(target_os = "windows")]
pub static PIP_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// True from the moment we forward a press until the matching release. Used to
/// suppress the click that would otherwise pause/leave PiP after a drag.
#[cfg(target_os = "windows")]
pub static NATIVE_DRAG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Whether the pointer actually moved during that press. A stationary press is
/// still an ordinary click, so single-click pause and double-click stay intact.
#[cfg(target_os = "windows")]
pub static NATIVE_MOVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Press origin in screen coordinates, for the moved threshold.
#[cfg(target_os = "windows")]
pub static DRAG_X: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
#[cfg(target_os = "windows")]
pub static DRAG_Y: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// Which edges the press hit (1 left, 2 right, 4 top, 8 bottom) and the client
/// size at press time. Used to predict the picture rectangle from the mouse
/// delta in the very same event, instead of reading a client rect that the OS
/// modal loop has not updated yet (that lag is what felt like "not following").
#[cfg(target_os = "windows")]
pub static DRAG_EDGES: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
#[cfg(target_os = "windows")]
pub static DRAG_START_CLIENT: parking_lot::Mutex<(i32, i32)> =
    parking_lot::Mutex::new((0, 0));
/// HWND of the native video child, so a hook-driven resize can move it in the
/// same mouse event instead of waiting for the frontend's IPC round-trip.
#[cfg(target_os = "windows")]
pub static VIDEO_HOST_HWND: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(0);
/// Video rectangle insets relative to the top-level client area (left, top,
/// right, bottom, physical px). Used to follow a native resize in real time.
#[cfg(target_os = "windows")]
pub static VIDEO_MARGINS: parking_lot::Mutex<Option<(i32, i32, i32, i32)>> =
    parking_lot::Mutex::new(None);

#[cfg(target_os = "windows")]
pub fn set_pip_active(on: bool) {
    PIP_ACTIVE.store(on, std::sync::atomic::Ordering::SeqCst);
    if on {
        *VIDEO_MARGINS.lock() = None;
    }
}
#[cfg(not(target_os = "windows"))]
pub fn set_pip_active(_on: bool) {}
#[cfg(target_os = "windows")]
pub fn set_video_margins(left: i32, top: i32, right: i32, bottom: i32) {
    *VIDEO_MARGINS.lock() = Some((left, top, right, bottom));
}
#[cfg(not(target_os = "windows"))]
pub fn set_video_margins(_left: i32, _top: i32, _right: i32, _bottom: i32) {}

/// Window procedure for the video host. Clicks are handled by the global mouse
/// hook (see `install_mouse_hook`); this proc only forwards mouse-move activity,
/// cursor hiding and Esc for the app's own chrome.
#[cfg(target_os = "windows")]
mod clicks {
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::OnceLock;
    use tauri::Emitter;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, GetAncestor, SetCursor, SetWindowLongPtrW, GA_ROOT, GWLP_WNDPROC,
        WM_KEYDOWN, WM_MOUSEMOVE, WM_SETCURSOR,
    };

    pub static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);
    pub static CLICKS_ENABLED: AtomicBool = AtomicBool::new(true);
    /// Top-level window of this app. The global mouse hook uses it to make sure
    /// a click really landed on the player window and not on another
    /// application whose window happens to overlap the same screen rectangle.
    pub static APP_ROOT: AtomicIsize = AtomicIsize::new(0);
    static APP: OnceLock<tauri::AppHandle> = OnceLock::new();
    static ORIGINAL: AtomicIsize = AtomicIsize::new(0);

    pub fn install(hwnd: HWND, app: tauri::AppHandle) {
        let _ = APP.set(app);
        unsafe {
            // Remember the app's top-level window for the global mouse hook.
            let root = GetAncestor(hwnd, GA_ROOT);
            APP_ROOT.store(root.0 as isize, Ordering::SeqCst);
            let original = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, host_proc as isize);
            ORIGINAL.store(original, Ordering::SeqCst);
        }
    }

    unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        // Clicks (single = pause, double = fullscreen) are handled exclusively
        // by the global low-level mouse hook in `install_mouse_hook`, which can
        // also see clicks that land on mpv's own child window. Handling them
        // here as well would fire every event twice.
        // Mouse activity comes exclusively from the global low-level hook, which
        // filters on real pointer movement. Forwarding every WM_MOUSEMOVE here as
        // well meant mpv repaints counted as "the user moved the mouse", so the
        // cursor and the controls reappeared the instant they were hidden —
        // most visibly on the very first play, which auto-enters fullscreen.
        // In PiP the native video child covers the whole client area, so it
        // swallows the top-level window's resize border and caption. Translate
        // hit-testing on the picture into the real window's edges/caption: the
        // OS then drives resize and drag itself, perfectly in sync with the
        // cursor. Only the outer ~12px act as resize handles so clicks in the
        // middle still pause / (double) toggle exactly as before.
        if msg == WM_MOUSEMOVE {
            return unsafe {
                windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, lparam)
            };
        }
        if msg == WM_SETCURSOR && CURSOR_HIDDEN.load(Ordering::SeqCst) {
            unsafe { let _ = SetCursor(None); }
            return LRESULT(1);
        }
        if msg == WM_KEYDOWN && wparam.0 == 0x1B {
            // Esc leaves fullscreen.
            if let Some(app) = APP.get() {
                let _ = app.emit("video-escape", ());
            }
            return LRESULT(0);
        }
        let original = ORIGINAL.load(Ordering::SeqCst);
        if original != 0 {
            let proc: windows::Win32::UI::WindowsAndMessaging::WNDPROC =
                std::mem::transmute(original);
            return unsafe { CallWindowProcW(proc, hwnd, msg, wparam, lparam) };
        }
        unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

#[cfg(target_os = "windows")]
fn install_click_router(hwnd: windows::Win32::Foundation::HWND, app: tauri::AppHandle) {
    clicks::install(hwnd, app);
}

/// Last rectangle MoveWindow was called with, shared between the frontend
/// path and the PiP drag hook so both agree and neither fights the other.
#[cfg(target_os = "windows")]
static LAST_BOUNDS: parking_lot::Mutex<Option<(i32, i32, i32, i32)>> =
    parking_lot::Mutex::new(None);

/// Last cut-out applied via SetWindowRgn. Repeated identical calls are dropped:
/// forcing a full-region repaint on every scroll frame of a subtitle menu made
/// the native picture flash black under the cut-out.
#[cfg(target_os = "windows")]
static LAST_HOLE: parking_lot::Mutex<Option<(i32, i32, i32, i32)>> =
    parking_lot::Mutex::new(None);

#[cfg(target_os = "windows")]
pub struct VideoHost {
    hwnd: isize,
    visible: std::sync::atomic::AtomicBool,
}

/// Follow a window resize/move driven by the PiP drag hook, in the same mouse
/// event: reposition the native picture to the new client area using the
/// insets the frontend last reported. No IPC round-trip, so the picture tracks
/// the cursor exactly instead of lagging a frame behind.
#[cfg(target_os = "windows")]
pub fn follow_window_resize() {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    let root = clicks::APP_ROOT.load(std::sync::atomic::Ordering::SeqCst);
    let mut client = RECT::default();
    if root == 0
        || unsafe { GetClientRect(HWND(root as *mut core::ffi::c_void), &mut client) }.is_err()
    {
        return;
    }
    follow_window_resize_at(client.right - client.left, client.bottom - client.top);
}

/// Reposition the native picture to fill the client area of the given size,
/// keeping the insets the frontend last reported. Callers in the PiP mouse
/// hook pass the *predicted* size from the mouse delta, because the OS modal
/// resize loop updates the real client rect a beat after our hook runs; using
/// that stale rect is what made the picture lag the cursor.
#[cfg(target_os = "windows")]
pub fn follow_window_resize_at(cw: i32, ch: i32) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::MoveWindow;
    let host = VIDEO_HOST_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if host == 0 {
        return;
    }
    let margins = *VIDEO_MARGINS.lock();
    let Some((left, top, right, bottom)) = margins else {
        return;
    };
    let width = (cw - left - right).max(1);
    let height = (ch - top - bottom).max(1);
    let wanted = (left, top, width, height);
    {
        let mut last = LAST_BOUNDS.lock();
        if *last == Some(wanted) {
            return;
        }
        *last = Some(wanted);
    }
    unsafe {
        let _ = MoveWindow(
            HWND(host as *mut core::ffi::c_void),
            left,
            top,
            width,
            height,
            false,
        );
    }
}

#[cfg(target_os = "windows")]
impl VideoHost {
    pub fn create(parent: isize) -> Option<Self> {
        Self::create_with(parent, None)
    }

    /// Create the host and (optionally) route mouse clicks to the app: mpv
    /// renders directly into this window, so its own input handling never sees
    /// the events.
    pub fn create_with(parent: isize, app: Option<tauri::AppHandle>) -> Option<Self> {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{HINSTANCE, HWND};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, HMENU, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WINDOW_EX_STYLE,
        };
        let class: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
        let title: Vec<u16> = "".encode_utf16().chain(Some(0)).collect();
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                0,
                100,
                100,
                HWND(parent as *mut core::ffi::c_void),
                HMENU::default(),
                HINSTANCE::default(),
                None,
            )
        }
        .ok()?;
        if hwnd.0.is_null() {
            None
        } else {
            if let Some(app) = app {
                install_click_router(hwnd, app);
            }
            VIDEO_HOST_HWND.store(hwnd.0 as isize, std::sync::atomic::Ordering::SeqCst);
            Some(Self {
                hwnd: hwnd.0 as isize,
                visible: std::sync::atomic::AtomicBool::new(false),
            })
        }
    }

    pub fn id(&self) -> isize {
        self.hwnd
    }

    fn hwnd(&self) -> windows::Win32::Foundation::HWND {
        windows::Win32::Foundation::HWND(self.hwnd as *mut core::ffi::c_void)
    }

    pub fn show(&self) {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, ShowWindow, HWND_TOP, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOW,
        };
        // Already on screen: re-showing re-orders the window (and re-attaches
        // the D3D surface) for nothing.
        if self.visible.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        unsafe {
            let _ = ShowWindow(self.hwnd(), SW_SHOW);
            // WebView2 is a sibling child window; put the video host above it.
            let _ = SetWindowPos(
                self.hwnd(),
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
        }
    }

    pub fn hide(&self) {
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
        self.visible.store(false, std::sync::atomic::Ordering::Release);
        unsafe {
            let _ = ShowWindow(self.hwnd(), SW_HIDE);
        }
    }

    /// Cut a rectangular hole out of the video window so webview popups (the
    /// subtitle/audio menus) show through without shrinking the picture.
    pub fn set_hole(&self, hole: Option<(i32, i32, i32, i32)>) {
        use windows::Win32::Graphics::Gdi::{
            CombineRgn, CreateRectRgn, DeleteObject, HGDIOBJ, HRGN, RGN_DIFF, SetWindowRgn,
        };
        // Skip identical updates. Scrolling a CC/subtitle menu can emit the same
        // hole many times per second; each SetWindowRgn(..., true) forces a full
        // repaint of the native picture, and the GPU swap chain then flashes
        // black under the cut-out. Only re-apply when the rectangle really moves.
        {
            let mut last = LAST_HOLE.lock();
            if *last == hole {
                return;
            }
            *last = hole;
        }
        unsafe {
            // redraw=FALSE is the key: SetWindowRgn(..., true) forces an
            // immediate full repaint of mpv's GPU-backed window on every hole
            // change (scrolling the 38-track CC menu changes it constantly).
            // That repaint races the swap chain and flashes a black rectangle
            // over the subtitles. With FALSE the region updates silently and
            // mpv's next present frame simply respects the new clip — no forced
            // repaint, no black flash. The webview menu paints into the hole on
            // its own, so it stays visible either way.
            let Some((x, y, width, height)) = hole else {
                let _ = SetWindowRgn(self.hwnd(), HRGN::default(), false);
                return;
            };
            let mut rect = windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(
                self.hwnd(),
                &mut rect,
            );
            let full = CreateRectRgn(rect.left, rect.top, rect.right, rect.bottom);
            let cut = CreateRectRgn(x, y, x + width, y + height);
            let _ = CombineRgn(full, full, cut, RGN_DIFF);
            let _ = SetWindowRgn(self.hwnd(), full, false);
            let _ = DeleteObject(HGDIOBJ(cut.0));
        }
    }

    pub fn set_bounds(&self, x: i32, y: i32, width: i32, height: i32) {
        use windows::Win32::UI::WindowsAndMessaging::MoveWindow;
        let wanted = (x, y, width.max(1), height.max(1));
        {
            // MoveWindow on an unchanged rectangle still resizes the swap chain.
            let mut last = LAST_BOUNDS.lock();
            if *last == Some(wanted) {
                return;
            }
            *last = Some(wanted);
        }
        // The window moved/resized, so a cached cut-out rectangle (relative to
        // the old client area) must be re-applied once, even if its numbers are
        // unchanged — force the next set_hole through the dedup guard.
        *LAST_HOLE.lock() = Some((i32::MIN, i32::MIN, i32::MIN, i32::MIN));
        unsafe {
            let _ = MoveWindow(self.hwnd(), x, y, wanted.2, wanted.3, true);
        }
    }

    /// Move the picture off-screen without hiding it. A webview dialog (the
    /// Settings panel) cannot paint above this native child window, and hiding
    /// the window makes gpu-next drop its swap chain, so the picture is parked
    /// far away instead: playback continues and the dialog becomes visible.
    pub fn park(&self) {
        use windows::Win32::UI::WindowsAndMessaging::MoveWindow;
        *LAST_BOUNDS.lock() = None;
        *LAST_HOLE.lock() = None;
        unsafe {
            let _ = MoveWindow(self.hwnd(), -30000, -30000, 320, 180, false);
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for VideoHost {
    fn drop(&mut self) {
        use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
        unsafe {
            let _ = DestroyWindow(self.hwnd());
        }
    }
}

/// Step the PiP window size directly from the hotkey thread.
///
/// This used to be done by emitting `pip-resize` and letting the frontend call
/// `setSize()`. That chain had three silent failure points: a `pipRef` guard,
/// a `devicePixelRatio` conversion, and a swallowed `.catch()`. The runtime
/// log proved the hotkey fired (id 13 eight times) while the window never
/// changed — i.e. the signal arrived but the frontend dropped it. Resizing
/// here, in Rust, removes the frontend entirely and is deterministic.
#[cfg(target_os = "windows")]
fn step_window_size(app: &tauri::AppHandle, grow: bool) {
    use tauri::Manager;
    const STEP_W: u32 = 40;
    const STEP_H: u32 = 25;
    // The normal player is a large window; PiP is compact. Floors adapt to the
    // monitor so hotkeys never fight the screen-size auto-sizing.
    let in_pip = PIP_ACTIVE.load(std::sync::atomic::Ordering::SeqCst);
    let Some(window) = app.get_webview_window("main") else {
        log::warn!("window-resize: no main window");
        return;
    };
    // Monitor size and the screen-adaptive default floor.
    let (sw, sh) = window
        .current_monitor().ok().flatten()
        .map(|m| { let s = *m.size(); (s.width, s.height) })
        .unwrap_or((1920, 1080));
    let longest = sw.max(sh);
    // Keep in sync with size_for_screen in lib.rs (7 tiers by monitor long edge).
    let scale = if longest <= 1366 { 0.80f64 }
        else if longest <= 1700 { 0.90 }
        else if longest <= 2000 { 1.00 }
        else if longest <= 2560 { 1.10 }
        else if longest <= 3000 { 1.22 }
        else if longest <= 3500 { 1.38 }
        else { 1.55 };
    // Ctrl+- floor: a comfortable window, not too small. Normal 960x600 scaled
    // (smaller than the 1200x780 default but still usable); PiP its own default.
    let (min_w, min_h) = if in_pip {
        ((900.0 * scale) as u32, (560.0 * scale) as u32)
    } else {
        ((960.0 * scale) as u32, (600.0 * scale) as u32)
    };
    let Ok(size) = window.inner_size() else {
        log::warn!("window-resize: could not read inner size");
        return;
    };
    let (w, h) = (size.width, size.height);
    // Growing the normal window close to the screen switches to real fullscreen.
    if grow && !in_pip {
        let target_w = w.saturating_add(STEP_W);
        let target_h = h.saturating_add(STEP_H);
        if target_w as f64 >= sw as f64 * 0.90 || target_h as f64 >= sh as f64 * 0.90 {
            crate::enter_fullscreen_from_hotkey(app);
            log::info!("window-resize: grew to {}x{} of {}x{} -> fullscreen", target_w, target_h, sw, sh);
            return;
        }
    }
    let next_w = if grow {
        w.saturating_add(STEP_W)
    } else {
        w.saturating_sub(STEP_W).max(min_w)
    };
    let next_h = if grow {
        h.saturating_add(STEP_H)
    } else {
        h.saturating_sub(STEP_H).max(min_h)
    };
    let (next_w, next_h) = (next_w.max(min_w), next_h.max(min_h));
    let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize {
        width: next_w,
        height: next_h,
    }));
    log::info!("window-resize ({}): {}x{} -> {}x{}", if in_pip { "pip" } else { "normal" }, w, h, next_w, next_h);
}

/// Registers EVERY keyboard shortcut with the OS via `RegisterHotKey`, instead
/// of sniffing raw keys with WH_KEYBOARD_LL low-level hooks.
///
/// Why the hooks were removed: a low-level hook must call `CallNextHookEx`
/// within a tight deadline and poll modifiers via `GetAsyncKeyState`. Under a
/// Chinese IME / focus changes that poll reports the wrong Ctrl state, so
/// `Ctrl` + main-row `+/-` never matched, and two competing keyboard hooks made
/// other keys stop working in PiP. `RegisterHotKey` lets Windows do the
/// modifier matching and delivers a clean `WM_HOTKEY`, so it works regardless
/// of focus, IME, or the native video window owning the keyboard. This is the
/// same mechanism that already proved reliable for playlist switching.
#[cfg(target_os = "windows")]
pub fn install_shortcut_hotkeys(app: tauri::AppHandle) {
    use tauri::Emitter;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, HWND};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, MOD_CONTROL, MOD_SHIFT, VK_DOWN, VK_Q, VK_UP,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, HWND_MESSAGE, TranslateMessage, MSG,
        WM_HOTKEY,
    };

    static APP: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();
    let _ = APP.set(app);

    std::thread::spawn(move || unsafe {
        let class: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
        let title: Vec<u16> = "infuse-hotkeys".encode_utf16().chain(Some(0)).collect();
        let Ok(hwnd) = CreateWindowExW(
            windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            PCWSTR(title.as_ptr()),
            windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            HINSTANCE::default(),
            None,
        ) else {
            log::warn!("hotkeys: could not create the message window");
            return;
        };

        // (id, modifiers, virtual key, label). Numpad +/- = volume, main-row
        // +/- (the pair left of Backspace) = PiP size. VK codes are literal to
        // avoid depending on crate constant names: VK_ADD 0x6B, VK_SUBTRACT 0x6D,
        // VK_0 0x30, VK_OEM_PLUS 0xBB, VK_OEM_MINUS 0xBD.
        let bindings: [(
            i32,
            windows::Win32::UI::Input::KeyboardAndMouse::HOT_KEY_MODIFIERS,
            u32,
            &str,
        ); 15] = [
            (1, MOD_CONTROL | MOD_SHIFT, VK_UP.0 as u32, "playlist-prev"),
            (2, MOD_CONTROL | MOD_SHIFT, VK_DOWN.0 as u32, "playlist-next"),
            (3, MOD_CONTROL, VK_UP.0 as u32, "playlist-prev"),
            (4, MOD_CONTROL, VK_DOWN.0 as u32, "playlist-next"),
            (5, MOD_CONTROL, VK_Q.0 as u32, "toggle-fill"),
            (6, MOD_CONTROL, 0x6B, "volume+"),
            (7, MOD_CONTROL, 0x6D, "volume-"),
            (8, MOD_CONTROL, 0x30, "mute"),
            // PiP size. The user asked for SHIFT + the main-row +/- pair
            // (left of Backspace), so Shift+= (VK_OEM_PLUS) grows and
            // Shift+- (VK_OEM_MINUS) shrinks — ids 13/14. Keep the Ctrl
            // variants too (ids 9..12) as a harmless second way in: they are
            // different modifier combinations, so they never collide. Register
            // as many variants as possible because a Chinese IME can grab
            // Ctrl+Shift / Shift for its own language switching before Windows
            // delivers the hotkey to us.
            (9, MOD_CONTROL, 0xBB, "pip-size+ (ctrl)"),
            (10, MOD_CONTROL, 0xBD, "pip-size- (ctrl)"),
            (11, MOD_CONTROL | MOD_SHIFT, 0xBB, "pip-size+ (ctrl+shift)"),
            (12, MOD_CONTROL | MOD_SHIFT, 0xBD, "pip-size- (ctrl+shift)"),
            (13, MOD_SHIFT, 0xBB, "pip-size+ (shift)"),
            (14, MOD_SHIFT, 0xBD, "pip-size- (shift)"),
            // Ctrl+A toggles always-on-top. VK_A = 0x41.
            (15, MOD_CONTROL, 0x41, "toggle-ontop (ctrl+a)"),
        ];
        for (id, modifiers, key, label) in bindings {
            match RegisterHotKey(hwnd, id, modifiers, key) {
                Ok(()) => log::info!("hotkeys: registered {label} (id {id})"),
                Err(error) => log::warn!("hotkeys: id {id} ({label}) failed: {error}"),
            }
        }

        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            if message.message == WM_HOTKEY {
                let id = message.wParam.0 as i32;
                if let Some(app) = APP.get() {
                    match id {
                        1 | 3 => {
                            let _ = app.emit("player-shortcut", "playlist-prev");
                        }
                        2 | 4 => {
                            let _ = app.emit("player-shortcut", "playlist-next");
                        }
                        5 => {
                            let _ = app.emit("player-shortcut", "toggle-fill");
                        }
                        6 => {
                            let _ = app.emit("volume-step", 5i32);
                        }
                        7 => {
                            let _ = app.emit("volume-step", -5i32);
                        }
                        8 => {
                            let _ = app.emit("volume-mute", ());
                        }
                        9 | 10 | 11 | 12 | 13 | 14 => {
                            // Ctrl/Shift + main-row +/- resizes the window in
                            // BOTH normal and PiP mode. Numpad +/- (ids 6/7)
                            // stays volume. step_window_size picks the right
                            // min size for the current mode so the big player
                            // never shrinks down into the tiny PiP range.
                            // Resize directly in Rust — no frontend round-trip.
                            let grow = id == 9 || id == 11 || id == 13;
                            log::info!("hotkey: window-resize {} (id {})", if grow { "+1" } else { "-1" }, id);
                            step_window_size(app, grow);
                        }
                        15 => {
                            // Ctrl+A toggles always-on-top. Handled in the
                            // frontend so the onTop state + UI label stay in
                            // sync; this global hotkey fires on EVERY page
                            // (library, player, settings) because RegisterHotKey
                            // works regardless of focus or which view is shown.
                            log::info!("hotkey: toggle-ontop (ctrl+a)");
                            let _ = app.emit("toggle-ontop", ());
                        }
                        _ => {}
                    }
                }
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    });
}

/// Screen-space rectangle of the video, kept for the low-level mouse hook.
#[cfg(target_os = "windows")]
pub static VIDEO_SCREEN_RECT: parking_lot::Mutex<Option<(i32, i32, i32, i32)>> =
    parking_lot::Mutex::new(None);

/// Screen-space rectangle of the whole app window (client area). The fullscreen
/// activity watcher uses it to tell when the pointer sits at the window's right
/// edge, which is what pulls in the playlist panel.
#[cfg(target_os = "windows")]
pub static WINDOW_SCREEN_RECT: parking_lot::Mutex<Option<(i32, i32, i32, i32)>> =
    parking_lot::Mutex::new(None);

/// Screen-space rectangle cut out of the native picture window so webview menus
/// can be drawn there. Clicks inside it belong to the menu, not to the video:
/// without this the mouse hook would treat a click on a menu row as "pause".
#[cfg(target_os = "windows")]
pub static HOLE_SCREEN_RECT: parking_lot::Mutex<Option<(i32, i32, i32, i32)>> =
    parking_lot::Mutex::new(None);

/// Screen-space origin (top-left) of the native picture window, so a hole given
/// in window-relative device pixels can be converted for the mouse hook.
#[cfg(target_os = "windows")]
pub static VIDEO_ORIGIN_SCREEN: parking_lot::Mutex<Option<(i32, i32)>> =
    parking_lot::Mutex::new(None);

/// Global mouse hook: mpv may create its own child window, so the host never
/// sees clicks. The hook only observes (never swallows) and turns left-button
/// releases inside the video area into video-click / video-double-click.
#[cfg(target_os = "windows")]
pub fn install_mouse_hook(app: tauri::AppHandle) {
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetAncestor, GetClientRect, GetMessageW, GetWindowRect,
        PostMessageW, SetForegroundWindow, SetWindowsHookExW, TranslateMessage, WindowFromPoint,
        GA_ROOT, MSLLHOOKSTRUCT, MSG, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
        WM_NCLBUTTONDOWN,
    };
    use tauri::Emitter;

    static APP: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();
    let _ = APP.set(app);

    unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        use std::sync::atomic::Ordering;
        // PiP drag / resize. The native video child covers the whole client
        // area and eats the top-level window's caption and resize border. A
        // press on the picture is therefore re-posted to the top-level window
        // as a *non-client* press (HTCAPTION to move, HTLEFT/…/HTBOTTOMRIGHT to
        // resize). Windows then runs its own modal move/size loop: perfectly
        // cursor-synced, and — crucially — guaranteed to end on button release
        // even if our hook is later skipped. Nothing is drawn per frame by us,
        // so there is no flicker and no stuck drag.
        // While a menu / dialog is open the frontend disables video clicks.
        // Honour that here too: a click on the modal backdrop (outside the
        // cut-out) must reach the webview and close the dialog, not start a
        // native window drag. This also keeps every control behaving exactly
        // as it does outside picture-in-picture.
        if code >= 0
            && wparam.0 as u32 == WM_LBUTTONDOWN
            && clicks::CLICKS_ENABLED.load(Ordering::SeqCst)
        {
            // Reset only on a fresh press — NEVER on every message, or the
            // MOUSEMOVE follow-up would immediately clear the flag and the
            // picture would refuse to follow the cursor ("打哪指哪" broken).
            NATIVE_DRAG.store(false, Ordering::SeqCst);
            NATIVE_MOVED.store(false, Ordering::SeqCst);
            // Normal mode is included now: pressing and dragging directly on
            // the picture moves the window (needed once the title bar hides on
            // idle). Only the video rectangle is handled, so buttons/control
            // bar still respond to a single click. PiP keeps its edge resize.
            let in_pip = PIP_ACTIVE.load(Ordering::SeqCst);
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };

            // ONLY the video picture is ours to handle. The control bar and
            // the title bar (minimise / maximise / close) must fall through to
            // the webview and Windows so a SINGLE click works. Swallowing the
            // first press on the whole window was exactly why every button
            // needed a double click and the window borders felt inert.
            let inside_video = VIDEO_SCREEN_RECT.lock().map_or(false, |rect| {
                let (x, y, width, height) = rect;
                info.pt.x >= x && info.pt.x <= x + width && info.pt.y >= y && info.pt.y <= y + height
            });
            let in_hole = HOLE_SCREEN_RECT.lock().map_or(false, |rect| {
                let (x, y, width, height) = rect;
                info.pt.x >= x && info.pt.x <= x + width && info.pt.y >= y && info.pt.y <= y + height
            });
            let on_our_window = unsafe {
                let under = WindowFromPoint(info.pt);
                let root = GetAncestor(under, GA_ROOT);
                let app_root = clicks::APP_ROOT.load(Ordering::SeqCst);
                app_root != 0 && !root.0.is_null() && root.0 as isize == app_root
            };
            if inside_video && on_our_window && !in_hole {
                // Every press on the picture starts a native-drag candidate,
                // including the 2nd press of a double click (touchpad users
                // double-tap then drag). On release, a real move suppresses the
                // click/double-click action; a stationary double tap still
                // toggles fullscreen. So: mouse = press-and-drag; touchpad =
                // double-tap-and-drag; plain click/double-click still work.
                let root = clicks::APP_ROOT.load(Ordering::SeqCst);
                if root != 0 {
                    let hwnd = HWND(root as *mut core::ffi::c_void);
                    // PiP: restore native edge resizing (picture fills the window).
                    // Normal mode: picture press is always HTCAPTION (move only);
                    // the OS-provided window border still handles real resizing.
                    const EDGE: i32 = 10;
                    let mut rect = RECT::default();
                    let (mut hit, mut edges): (usize, u8) = (2, 0); // HTCAPTION / none
                    if in_pip && unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
                        let left = info.pt.x - rect.left <= EDGE;
                        let right = rect.right - info.pt.x <= EDGE;
                        let top = info.pt.y - rect.top <= EDGE;
                        let bottom = rect.bottom - info.pt.y <= EDGE;
                        // WM_NCLBUTTONDOWN hit-test codes (winuser.h).
                        hit = match (left, right, top, bottom) {
                            (true, _, true, _) => 13,   // HTTOPLEFT
                            (_, true, true, _) => 14,  // HTTOPRIGHT
                            (true, _, _, true) => 16,  // HTBOTTOMLEFT
                            (_, true, _, true) => 17,  // HTBOTTOMRIGHT
                            (true, _, _, _) => 10,     // HTLEFT
                            (_, true, _, _) => 11,     // HTRIGHT
                            (_, _, true, _) => 12,     // HTTOP
                            (_, _, _, true) => 15,     // HTBOTTOM
                            _ => 2,                   // HTCAPTION (move)
                        };
                        if left { edges |= 1; }
                        if right { edges |= 2; }
                        if top { edges |= 4; }
                        if bottom { edges |= 8; }
                    }
                    // WM_NCLBUTTONDOWN carries screen coords packed as MAKELPARAM.
                    let xy = ((info.pt.y as isize) << 16) | ((info.pt.x as isize) & 0xffff);
                    unsafe {
                        let _ = PostMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(hit), LPARAM(xy));
                    }
                    DRAG_EDGES.store(edges, Ordering::SeqCst);
                    if edges != 0 {
                        let mut client = RECT::default();
                        if unsafe { GetClientRect(hwnd, &mut client) }.is_ok() {
                            *DRAG_START_CLIENT.lock() =
                                (client.right - client.left, client.bottom - client.top);
                        }
                    }
                    NATIVE_DRAG.store(true, Ordering::SeqCst);
                    DRAG_X.store(info.pt.x, Ordering::SeqCst);
                    DRAG_Y.store(info.pt.y, Ordering::SeqCst);
                    // Swallow the client press so mpv never also pauses. The
                    // non-client press posted above still reaches the OS loop.
                    return LRESULT(1);
                }
            }
        }
        // Any movement over the app counts as activity: fullscreen hides the
        // controls and the cursor after five idle seconds, and only a global
        // hook sees movement that lands on mpv's own child window.
        if code >= 0 && wparam.0 as u32 == WM_MOUSEMOVE {
            static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            // An active PiP drag is driven by Windows' native modal move/resize
            // loop (started by the WM_NCLBUTTONDOWN posted on press). Our job
            // here is only to keep the native picture glued to the new client
            // area with zero IPC lag, and to remember that this press actually
            // moved so the matching release is not treated as a click.
            // Crucially we never move the top-level window ourselves: the OS
            // loop is lighter, perfectly cursor-synced, and cannot get stuck.
            if NATIVE_DRAG.load(Ordering::SeqCst) {
                // Self-heal: if the button is already up but we never saw the
                // LBUTTONUP (a low-level hook can be skipped under load), clear
                // the flag so a later plain click is not swallowed.
                if unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } >= 0 {
                    NATIVE_DRAG.store(false, Ordering::SeqCst);
                } else {
                    let dx = info.pt.x - DRAG_X.load(Ordering::SeqCst);
                    let dy = info.pt.y - DRAG_Y.load(Ordering::SeqCst);
                    if dx.abs() + dy.abs() >= 4 {
                        NATIVE_MOVED.store(true, Ordering::SeqCst);
                    }
                    // Predict the new client size straight from the cursor
                    // delta. The OS modal resize loop only updates the real
                    // client rect one message later, so reading it here would
                    // make the picture trail the cursor ("不跟手 / 打哪指哪").
                    let edges = DRAG_EDGES.load(Ordering::SeqCst);
                    if edges != 0 {
                        let (c0w, c0h) = *DRAG_START_CLIENT.lock();
                        // Keep the predicted picture floor in sync with the
                        // PiP window's real minimum (900x560), otherwise the
                        // picture would shrink below what the OS allows and
                        // drift out of alignment while dragging an edge.
                        let min_w = 900;
                        let min_h = 560;
                        let mut cw = c0w;
                        let mut ch = c0h;
                        if edges & 1 != 0 { cw = (c0w - dx).max(min_w); }
                        if edges & 2 != 0 { cw = (c0w + dx).max(min_w); }
                        if edges & 4 != 0 { ch = (c0h - dy).max(min_h); }
                        if edges & 8 != 0 { ch = (c0h + dy).max(min_h); }
                        follow_window_resize_at(cw, ch);
                    }
                    // A drag must not also wake the controls as "activity".
                    return unsafe { CallNextHookEx(None, code, wparam, lparam) };
                }
            }
            let over_app = WINDOW_SCREEN_RECT.lock().map_or(false, |rect| {
                let (x, y, width, height) = rect;
                info.pt.x >= x && info.pt.x <= x + width && info.pt.y >= y && info.pt.y <= y + height
            });
            if over_app {
                // Only real movement counts as activity. A single pixel of
                // jitter is not: the pointer resting on the window after a
                // click used to wake the controls (and the cursor) immediately,
                // which is why the very first frame of a video never stayed
                // clean. Three pixels is small enough to feel instant and large
                // enough to ignore hand tremor.
                static LAST_POINT: std::sync::Mutex<Option<(i32, i32)>> =
                    std::sync::Mutex::new(None);
                {
                    let mut previous_point = LAST_POINT
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    if let Some((last_x, last_y)) = *previous_point {
                        let moved = (info.pt.x - last_x).abs() + (info.pt.y - last_y).abs();
                        // 12px: a resting high-DPI mouse drifts several px on its
                        // own. 3px counted that drift as activity and reset the
                        // 5s idle timer forever, so the cursor/controls never hid.
                        if moved < 12 {
                            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
                        }
                    }
                    *previous_point = Some((info.pt.x, info.pt.y));
                }
                // ~30 Hz is plenty and keeps the hook cheap.
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|value| value.as_millis() as u64)
                    .unwrap_or(0);
                let previous = LAST.load(std::sync::atomic::Ordering::Relaxed);
                if now.saturating_sub(previous) > 33
                    && LAST
                        .compare_exchange(
                            previous,
                            now,
                            std::sync::atomic::Ordering::Relaxed,
                            std::sync::atomic::Ordering::Relaxed,
                        )
                        .is_ok()
                {
                    if let Some(app) = APP.get() {
                        let _ = app.emit("video-activity", ());
                    }
                }
            }
        }
        if code >= 0 && wparam.0 as u32 == WM_LBUTTONUP {
            // A completed PiP drag/resize must not be mistaken for a pause or
            // a double click. But the release MUST be passed on to Windows:
            // the OS modal move/size loop needs it to finish. Swallowing it is
            // exactly what made a drag appear to continue after the button was
            // released. A stationary press (no movement) still falls through
            // to the normal click / double-click handling below.
            let was_drag = NATIVE_DRAG.swap(false, Ordering::SeqCst);
            let moved = NATIVE_MOVED.swap(false, Ordering::SeqCst);
            if was_drag && moved {
                return unsafe { CallNextHookEx(None, code, wparam, lparam) };
            }
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let inside = VIDEO_SCREEN_RECT.lock().map_or(false, |rect| {
                let (x, y, width, height) = rect;
                info.pt.x >= x && info.pt.x <= x + width && info.pt.y >= y && info.pt.y <= y + height
            });
            // A hole cut for a webview popup belongs to the popup: a click there
            // must reach the menu row, not pause the video.
            let in_hole = HOLE_SCREEN_RECT.lock().map_or(false, |rect| {
                let (x, y, width, height) = rect;
                info.pt.x >= x && info.pt.x <= x + width && info.pt.y >= y && info.pt.y <= y + height
            });
            // The hook is global. Only a click that actually lands on this
            // app's window (and inside the picture rectangle) may pause or
            // toggle fullscreen. Otherwise clicking in another application
            // that overlaps the same screen area would control the video.
            let on_our_window = unsafe {
                let under = WindowFromPoint(info.pt);
                let root = GetAncestor(under, GA_ROOT);
                let app_root = clicks::APP_ROOT.load(std::sync::atomic::Ordering::SeqCst);
                app_root != 0 && !root.0.is_null() && root.0 as isize == app_root
            };
            if !inside || in_hole || !on_our_window {
                return unsafe { CallNextHookEx(None, code, wparam, lparam) };
            }
            if !clicks::CLICKS_ENABLED.load(std::sync::atomic::Ordering::SeqCst) {
                // A menu is open: the click dismisses it instead of pausing.
                if let Some(app) = APP.get() {
                    let _ = app.emit("video-menu-dismiss", ());
                }
                return unsafe { CallNextHookEx(None, code, wparam, lparam) };
            }
            {
                // One click pauses; a double click only toggles fullscreen.
                // A generation counter cancels the first click's delayed action
                // deterministically, even when clicks arrive faster than the
                // timer thread wakes. This avoids duplicate pause/fullscreen
                // events that previously stole focus and made controls inert.
                static CLICK_GENERATION: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                static LAST_CLICK_MS: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                const DOUBLE_CLICK_MS: u64 = 500;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|value| value.as_millis() as u64)
                    .unwrap_or(0);
                let previous = LAST_CLICK_MS.load(std::sync::atomic::Ordering::SeqCst);
                let is_double = previous != 0 && now.saturating_sub(previous) <= DOUBLE_CLICK_MS;
                if is_double {
                    LAST_CLICK_MS.store(0, std::sync::atomic::Ordering::SeqCst);
                    CLICK_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if let Some(app) = APP.get() {
                        let root = clicks::APP_ROOT.load(std::sync::atomic::Ordering::SeqCst);
                        if root != 0 {
                            unsafe { let _ = SetForegroundWindow(HWND(root as *mut core::ffi::c_void)); }
                        }
                        let _ = app.emit("video-double-click", ());
                    }
                } else {
                    LAST_CLICK_MS.store(now, std::sync::atomic::Ordering::SeqCst);
                    let generation = CLICK_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if let Some(app) = APP.get() {
                        let app = app.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(std::time::Duration::from_millis(DOUBLE_CLICK_MS));
                            if CLICK_GENERATION.load(std::sync::atomic::Ordering::SeqCst) == generation {
                                LAST_CLICK_MS.store(0, std::sync::atomic::Ordering::SeqCst);
                                let _ = app.emit("video-click", ());
                            }
                        });
                    }
                }
            }
        }
        // Do not pass a double-click into the child mpv window: its default
        // binding races the app-level fullscreen handler and toggles twice.
        if code >= 0 && wparam.0 as u32 == windows::Win32::UI::WindowsAndMessaging::WM_LBUTTONDBLCLK {
            return LRESULT(1);
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    std::thread::spawn(move || unsafe {
        let _hook = SetWindowsHookExW(WH_MOUSE_LL, Some(hook_proc), None, 0);
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    });
}

#[cfg(target_os = "windows")]
pub fn set_clicks_enabled(enabled: bool) {
    clicks::CLICKS_ENABLED.store(enabled, std::sync::atomic::Ordering::SeqCst);
}

/// Shows or hides the pointer over the whole player window.
///
/// This used to be a no-op, so the pointer stayed visible while the controls
/// faded out. Hiding is paired with an immediate `SetCursor(NULL)` because
/// Windows only re-asks on `WM_SETCURSOR`, which is not sent when nothing moves;
/// every show/hide path in the UI sets it back, so it cannot get stuck.
#[cfg(target_os = "windows")]
pub fn set_cursor_hidden(hidden: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{LoadCursorW, SetCursor, ShowCursor, IDC_ARROW};

    let was_hidden = clicks::CURSOR_HIDDEN.swap(hidden, std::sync::atomic::Ordering::SeqCst);
    log::info!("cursor: hidden={hidden}");
    if was_hidden == hidden {
        // Already in the requested state: keep the display counter balanced.
        return;
    }
    unsafe {
        if hidden {
            // `SetCursor(NULL)` only covers windows whose cursor messages we
            // handle, so the pointer reappeared the moment it sat on mpv's own
            // picture surface. The display counter is process-wide and does not
            // care which window is underneath.
            ShowCursor(false);
            let _ = SetCursor(None);
        } else {
            ShowCursor(true);
            if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                let _ = SetCursor(arrow);
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub struct VideoHost;

#[cfg(not(target_os = "windows"))]
impl VideoHost {
    pub fn create(_parent: isize) -> Option<Self> {
        None
    }
    pub fn id(&self) -> isize {
        0
    }
    pub fn show(&self) {}
    pub fn hide(&self) {}
    pub fn set_bounds(&self, _x: i32, _y: i32, _width: i32, _height: i32) {}
    pub fn park(&self) {}
    pub fn set_hole(&self, _hole: Option<(i32, i32, i32, i32)>) {}
}

pub struct VideoHostState(pub Option<VideoHost>);
