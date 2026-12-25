//! Native tool window, independent of the hidden eframe settings viewport.
use anyhow::{ensure, Result};
use std::{
    cell::RefCell,
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, AtomicIsize, Ordering},
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Controls::SetWindowTheme,
        HiDpi::{GetDpiForSystem, GetDpiForWindow},
        WindowsAndMessaging::*,
    },
};

const COPY: usize = 1001;
const CLOSE: usize = 1002;
const HEADING: i32 = 1003;
const SPEAK: usize = 1004;
const STATUS_CTRL: i32 = 1005;
const FOOTER_CTRL: i32 = 1006;
const PIN: usize = 1007;
const TIMER_COPY_RESET: usize = 1;
const UPDATE_SCROLLBAR: u32 = WM_APP + 31;
const OUTSIDE_CLICK: u32 = WM_APP + 32;
const SPEECH_UPDATE: u32 = WM_APP + 33;
static ACTIVE_WINDOW: AtomicIsize = AtomicIsize::new(0);
static AUTO_CLOSE: AtomicBool = AtomicBool::new(true);
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
#[cfg(test)]
fn native_lines(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}
fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}
unsafe fn place_children(items: &[(HWND, i32, i32, i32, i32)]) {
    let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOCOPYBITS;
    let mut hdwp = BeginDeferWindowPos(items.len() as i32);
    if !hdwp.is_null() {
        for &(hwnd, x, y, w, h) in items {
            hdwp = DeferWindowPos(hdwp, hwnd, null_mut(), x, y, w, h, flags);
            if hdwp.is_null() {
                break;
            }
        }
        if !hdwp.is_null() && EndDeferWindowPos(hdwp) != 0 {
            return;
        }
    }
    for &(hwnd, x, y, w, h) in items {
        SetWindowPos(hwnd, null_mut(), x, y, w, h, flags);
    }
}
fn inside(rect: &RECT, point: POINT) -> bool {
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
}
fn footer_hint(pinned: bool, auto_close: bool) -> &'static str {
    if pinned {
        "已置顶 · 不自动关闭"
    } else if auto_close {
        "点击窗外自动关闭"
    } else {
        "自动关闭已关闭"
    }
}
fn pin_label(pinned: bool) -> &'static str {
    if pinned {
        "📌 已置顶"
    } else {
        "📌 置顶"
    }
}
pub unsafe fn close_active() {
    let window = ACTIVE_WINDOW.load(Ordering::SeqCst) as HWND;
    if !window.is_null() {
        DestroyWindow(window);
    }
    crate::quick_popup::close_active();
}

/// Called by the existing mouse hook. Never changes focus or blocks on UI work.
pub fn mouse_down(point: POINT) {
    crate::quick_popup::mouse_down(point);
    let window = ACTIVE_WINDOW.load(Ordering::SeqCst) as HWND;
    if window.is_null() || !AUTO_CLOSE.load(Ordering::SeqCst) {
        return;
    }
    unsafe {
        PostMessageW(window, OUTSIDE_CLICK, point.x as usize, point.y as isize);
    }
}

struct State {
    token: u64,
    owned: bool,
    pinned: bool,
    text: String,
    heading: HWND,
    pin: HWND,
    status: HWND,
    body: HWND,
    copy: HWND,
    close: HWND,
    speak: HWND,
    source: String,
    speech: Option<crate::speech::Speech>,
    last_playing: bool,
    status_error: bool,
    last_speech_error: Option<String>,
    mouse_hook: Option<crate::platform::HookGuard>,
    footer: HWND,
    font: HFONT,
    font_family: String,
    font_size: u32,
    scale: f32,
}
impl State {
    fn new(token: u64, font_family: String, font_size: u32) -> Self {
        Self {
            token,
            owned: false,
            pinned: false,
            text: String::new(),
            heading: null_mut(),
            pin: null_mut(),
            status: null_mut(),
            body: null_mut(),
            copy: null_mut(),
            close: null_mut(),
            speak: null_mut(),
            source: String::new(),
            speech: None,
            last_playing: false,
            status_error: false,
            last_speech_error: None,
            mouse_hook: None,
            footer: null_mut(),
            font: null_mut(),
            font_family,
            font_size,
            scale: 1.0,
        }
    }
    fn px(&self, value: i32) -> i32 {
        (value as f32 * self.scale).round() as i32
    }
    fn sync_mouse_hook(&mut self) {
        let need_hook = !self.pinned && AUTO_CLOSE.load(Ordering::SeqCst);
        if need_hook {
            if self.mouse_hook.is_none() {
                self.mouse_hook = crate::platform::acquire_mouse_hook().ok();
            }
        } else {
            self.mouse_hook = None;
        }
    }
    unsafe fn sync_speech_ui(&mut self, window: HWND) {
        let Some(speech) = &self.speech else {
            return;
        };
        let status = speech.status();
        if status.playing != self.last_playing {
            self.last_playing = status.playing;
            SetWindowTextW(
                self.speak,
                wide(if status.playing {
                    "■ 停止"
                } else {
                    "🔊 朗读英文"
                })
                .as_ptr(),
            );
        }
        if status.error != self.last_speech_error {
            self.last_speech_error = status.error.clone();
            if let Some(error) = status.error {
                self.status_error = true;
                SetWindowTextW(self.status, wide(&error).as_ptr());
                ShowWindow(self.status, SW_SHOWNOACTIVATE);
                self.layout(window);
            }
        }
    }
    unsafe fn font(&mut self, window: HWND) {
        self.scale = GetDpiForWindow(window).max(96) as f32 / 96.;
        let font = CreateFontW(
            -self.px(14),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            wide("Microsoft YaHei UI").as_ptr(),
        );
        if !font.is_null() {
            for child in [
                self.heading,
                self.pin,
                self.status,
                self.copy,
                self.close,
                self.speak,
                self.footer,
            ] {
                if !child.is_null() {
                    SendMessageW(child, WM_SETFONT, font as usize, 1);
                }
            }
            if !self.font.is_null() {
                DeleteObject(self.font);
            }
            self.font = font;
        }
    }
    unsafe fn update_scrollbar(&self) {
        crate::richedit::update_scrollbar(self.body, self.font);
    }
    unsafe fn layout(&self, window: HWND) {
        let mut rect: RECT = zeroed();
        GetClientRect(window, &mut rect);
        let w = rect.right;
        let h = rect.bottom;
        let p = self.px(18);
        let pin_w = self.px(88);
        let body_top = if GetWindowTextLengthW(self.status) > 0 {
            76
        } else {
            50
        };
        let bottom = h - self.px(46);
        place_children(&[
            (
                self.heading,
                p,
                p,
                (w - 2 * p - pin_w - self.px(8)).max(self.px(100)),
                self.px(24),
            ),
            (self.pin, w - p - pin_w, self.px(14), pin_w, self.px(28)),
            (self.status, p, self.px(46), w - 2 * p, self.px(22)),
            (
                self.body,
                p,
                self.px(body_top),
                w - 2 * p,
                (h - self.px(body_top + 62)).max(self.px(40)),
            ),
            (
                self.speak,
                w - p - self.px(310),
                bottom,
                self.px(96),
                self.px(30),
            ),
            (
                self.footer,
                p,
                bottom,
                (w - 2 * p - self.px(318)).max(self.px(130)),
                self.px(30),
            ),
            (
                self.copy,
                w - p - self.px(204),
                bottom,
                self.px(112),
                self.px(30),
            ),
            (
                self.close,
                w - p - self.px(80),
                bottom,
                self.px(80),
                self.px(30),
            ),
        ]);
        RedrawWindow(
            window,
            null(),
            null_mut(),
            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
        );
        PostMessageW(window, UPDATE_SCROLLBAR, 0, 0);
    }
}
impl Drop for State {
    fn drop(&mut self) {
        unsafe {
            if !self.font.is_null() {
                DeleteObject(self.font);
            }
        }
    }
}
unsafe fn child(parent: HWND, class: &str, text: &str, style: u32, id: usize) -> HWND {
    CreateWindowExW(
        0,
        wide(class).as_ptr(),
        wide(text).as_ptr(),
        WS_CHILD | WS_VISIBLE | style,
        0,
        0,
        1,
        1,
        parent,
        id as HMENU,
        GetModuleHandleW(null()),
        null(),
    )
}
unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        let create = &*(l as *const CREATESTRUCTW);
        SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize);
        return 1;
    }
    // Painting and control notifications can reenter during SendMessage or
    // MoveWindow. Do not alias a mutable Rust state reference across Win32 calls.
    if message == WM_ERASEBKGND || message == WM_CTLCOLORSTATIC || message == WM_CTLCOLOREDIT {
        let dc = w as HDC;
        SetBkColor(dc, rgb(17, 24, 32));
        SetDCBrushColor(dc, rgb(17, 24, 32));
        let brush = GetStockObject(DC_BRUSH) as HBRUSH;
        if message == WM_ERASEBKGND {
            let mut rect = zeroed();
            GetClientRect(window, &mut rect);
            FillRect(dc, &rect, brush);
            return 1;
        }
        let ctrl_id = GetDlgCtrlID(l as HWND);
        let color = if ctrl_id == HEADING {
            rgb(114, 232, 190)
        } else if ctrl_id == STATUS_CTRL {
            let pointer = GetWindowLongPtrW(window, GWLP_USERDATA) as *const RefCell<State>;
            let is_err =
                !pointer.is_null() && (*pointer).try_borrow().is_ok_and(|s| s.status_error);
            if is_err {
                rgb(255, 188, 110)
            } else {
                rgb(135, 153, 173)
            }
        } else if ctrl_id == FOOTER_CTRL {
            rgb(135, 153, 173)
        } else {
            rgb(229, 236, 242)
        };
        SetTextColor(dc, color);
        return brush as LRESULT;
    }
    let pointer = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut RefCell<State>;
    if pointer.is_null() {
        return DefWindowProcW(window, message, w, l);
    }
    let cell = &*pointer;
    if message == WM_NCDESTROY {
        let owned = cell.borrow().owned;
        ACTIVE_WINDOW
            .compare_exchange(window as isize, 0, Ordering::SeqCst, Ordering::SeqCst)
            .ok();
        SetWindowLongPtrW(window, GWLP_USERDATA, 0);
        if owned {
            drop(Box::from_raw(pointer));
        }
        return DefWindowProcW(window, message, w, l);
    }
    if message == WM_COMMAND && w >> 16 != 0 {
        return 0;
    }
    if message == OUTSIDE_CLICK {
        let point = POINT {
            x: w as i32,
            y: l as i32,
        };
        let mut rect = zeroed();
        let pinned = cell.try_borrow().map_or(true, |s| s.pinned);
        if !pinned
            && AUTO_CLOSE.load(Ordering::SeqCst)
            && ACTIVE_WINDOW.load(Ordering::SeqCst) == window as isize
            && GetWindowRect(window, &mut rect) != 0
            && !inside(&rect, point)
        {
            PostMessageW(window, WM_CLOSE, 0, 0);
        }
        return 0;
    }
    if message == WM_CLOSE {
        if cell.try_borrow_mut().is_err() {
            PostMessageW(window, WM_CLOSE, 0, 0);
        } else {
            DestroyWindow(window);
        }
        return 0;
    }
    if (message == WM_COMMAND && w & 0xffff == CLOSE) || (message == WM_KEYDOWN && w == 0x1B) {
        PostMessageW(window, WM_CLOSE, 0, 0);
        return 0;
    }
    // Only borrow `cell` inside arms that need it; never hold a borrow across
    // `DefWindowProcW` (e.g. `WM_NCLBUTTONDOWN` / `WM_SYSCOMMAND` modal resize loops
    // or `WM_WINDOWPOSCHANGED`), which synchronously dispatch `WM_SIZE`.
    match message {
        WM_CREATE => {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return -1;
            };
            state.heading = child(
                window,
                "STATIC",
                "FluentKey · 中文翻译",
                0,
                HEADING as usize,
            );
            state.pin = child(window, "BUTTON", pin_label(false), WS_TABSTOP, PIN);
            state.status = child(
                window,
                "STATIC",
                "正在翻译选中的文字…",
                0,
                STATUS_CTRL as usize,
            );
            state.body = crate::richedit::create_readonly(
                window,
                "请稍候…",
                0,
                0,
                rgb(17, 24, 32),
                &state.font_family,
                state.font_size as i32,
            );
            state.copy = child(window, "BUTTON", "复制译文", WS_TABSTOP, COPY);
            state.close = child(window, "BUTTON", "关闭", WS_TABSTOP, CLOSE);
            state.speak = child(window, "BUTTON", "🔊 朗读英文", WS_TABSTOP, SPEAK);
            EnableWindow(state.speak, 0);
            state.sync_mouse_hook();
            let hint = footer_hint(state.pinned, AUTO_CLOSE.load(Ordering::SeqCst));
            state.footer = child(window, "STATIC", hint, 0, FOOTER_CTRL as usize);
            if [
                state.heading,
                state.pin,
                state.status,
                state.body,
                state.copy,
                state.close,
                state.footer,
            ]
            .iter()
            .any(|window| window.is_null())
            {
                return -1;
            }
            EnableWindow(state.copy, 0);
            state.font(window);
            let theme = wide("DarkMode_Explorer");
            for control in [state.body, state.pin, state.copy, state.close, state.speak] {
                SetWindowTheme(control, theme.as_ptr(), null());
            }
            let dark: i32 = 1;
            DwmSetWindowAttribute(
                window,
                20,
                &dark as *const _ as *const _,
                size_of::<i32>() as u32,
            );
            let corner_round: i32 = 2;
            DwmSetWindowAttribute(
                window,
                33,
                &corner_round as *const _ as *const _,
                size_of::<i32>() as u32,
            );
            let border = rgb(43, 53, 66);
            DwmSetWindowAttribute(
                window,
                34,
                &border as *const _ as *const _,
                size_of::<u32>() as u32,
            );
            state.layout(window);
            0
        }
        UPDATE_SCROLLBAR => {
            if let Ok(state) = cell.try_borrow() {
                state.update_scrollbar();
            }
            0
        }
        SPEECH_UPDATE => {
            if let Ok(mut state) = cell.try_borrow_mut() {
                state.sync_speech_ui(window);
            }
            0
        }
        WM_TIMER => {
            if w == TIMER_COPY_RESET {
                KillTimer(window, TIMER_COPY_RESET);
                if let Ok(state) = cell.try_borrow() {
                    SetWindowTextW(state.copy, wide("复制译文").as_ptr());
                }
            }
            0
        }
        WM_SIZE => {
            if let Ok(state) = cell.try_borrow() {
                state.layout(window);
            }
            0
        }
        WM_GETMINMAXINFO => {
            if let Ok(state) = cell.try_borrow() {
                let info = &mut *(l as *mut MINMAXINFO);
                info.ptMinTrackSize = POINT {
                    x: state.px(500),
                    y: state.px(280),
                };
            }
            0
        }
        WM_DPICHANGED => {
            if let Ok(mut state) = cell.try_borrow_mut() {
                state.font(window);
            }
            let rect = &*(l as *const RECT);
            SetWindowPos(
                window,
                null_mut(),
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if let Ok(state) = cell.try_borrow() {
                state.layout(window);
            }
            0
        }
        WM_COMMAND => {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return 0;
            };
            match w & 0xffff {
                PIN => {
                    state.pinned = !state.pinned;
                    state.sync_mouse_hook();
                    let pinned = state.pinned;
                    let (pin_hwnd, footer_hwnd) = (state.pin, state.footer);
                    drop(state);
                    SetWindowTextW(pin_hwnd, wide(pin_label(pinned)).as_ptr());
                    SetWindowTextW(
                        footer_hwnd,
                        wide(footer_hint(pinned, AUTO_CLOSE.load(Ordering::SeqCst))).as_ptr(),
                    );
                    SetWindowPos(
                        window,
                        if pinned { HWND_TOPMOST } else { HWND_NOTOPMOST },
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                SPEAK if !state.source.is_empty() => {
                    let source = state.source.clone();
                    let hwnd_raw = window as isize;
                    let speech = state.speech.get_or_insert_with(|| {
                        crate::speech::Speech::with_notifier(move || unsafe {
                            PostMessageW(hwnd_raw as HWND, SPEECH_UPDATE, 0, 0);
                        })
                    });
                    if speech.status().playing {
                        speech.stop();
                    } else {
                        speech.play(&source);
                    }
                    state.sync_speech_ui(window);
                }
                COPY if !state.text.is_empty() => {
                    let copied = crate::platform::copy_markdown_to_clipboard(&state.text).is_ok();
                    if copied {
                        SetTimer(window, TIMER_COPY_RESET, 1500, None);
                    } else {
                        KillTimer(window, TIMER_COPY_RESET);
                    }
                    SetWindowTextW(
                        state.copy,
                        wide(if copied {
                            "已复制 ✓"
                        } else {
                            "复制失败，重试"
                        })
                        .as_ptr(),
                    );
                }
                _ => {}
            }
            0
        }
        _ => DefWindowProcW(window, message, w, l),
    }
}

pub struct TranslationPopup {
    window: HWND,
    font_family: String,
    font_size: u32,
}
impl Default for TranslationPopup {
    fn default() -> Self {
        Self {
            window: null_mut(),
            font_family: crate::config::DEFAULT_POPUP_FONT_FAMILY.into(),
            font_size: crate::config::DEFAULT_POPUP_FONT_SIZE,
        }
    }
}
impl TranslationPopup {
    fn current(&self) -> bool {
        !self.window.is_null()
            && ACTIVE_WINDOW.load(Ordering::SeqCst) == self.window as isize
            && unsafe { IsWindow(self.window) } != 0
    }
    pub fn close(&mut self) {
        if self.current() {
            unsafe {
                DestroyWindow(self.window);
            }
        }
        self.window = null_mut();
    }
    pub fn set_auto_close(&mut self, enabled: bool) {
        AUTO_CLOSE.store(enabled, Ordering::SeqCst);
        if self.current() {
            unsafe {
                let cell =
                    &*(GetWindowLongPtrW(self.window, GWLP_USERDATA) as *const RefCell<State>);
                let (footer, pinned) = {
                    let mut s = cell.borrow_mut();
                    s.sync_mouse_hook();
                    (s.footer, s.pinned)
                };
                SetWindowTextW(footer, wide(footer_hint(pinned, enabled)).as_ptr());
            }
        }
    }
    pub fn set_font(&mut self, family: &str, size: u32) {
        self.font_family = if family.trim().is_empty() {
            crate::config::DEFAULT_POPUP_FONT_FAMILY.into()
        } else {
            family.trim().to_owned()
        };
        self.font_size = size.clamp(8, 24);
        if self.current() {
            unsafe {
                let cell =
                    &*(GetWindowLongPtrW(self.window, GWLP_USERDATA) as *const RefCell<State>);
                let (body, text, is_err, fam, sz) = {
                    let mut s = cell.borrow_mut();
                    s.font_family = self.font_family.clone();
                    s.font_size = self.font_size;
                    (
                        s.body,
                        s.text.clone(),
                        s.status_error,
                        s.font_family.clone(),
                        s.font_size as i32,
                    )
                };
                if !text.is_empty() {
                    if is_err {
                        crate::richedit::set_plain_text(body, &text, &fam, sz);
                    } else {
                        crate::richedit::set_markdown(body, &text, &fam, sz);
                    }
                    PostMessageW(self.window, UPDATE_SCROLLBAR, 0, 0);
                }
            }
        }
    }
    pub fn loading(&mut self, token: u64, auto_close: bool) -> Result<()> {
        self.close();
        AUTO_CLOSE.store(auto_close, Ordering::SeqCst);
        unsafe {
            let class = wide("FluentKey.TranslationPopup");
            let module = GetModuleHandleW(null());
            let spec = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(window_proc),
                hInstance: module,
                lpszClassName: class.as_ptr(),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                ..zeroed()
            };
            RegisterClassW(&spec);
            let mut point = POINT { x: 0, y: 0 };
            GetCursorPos(&mut point);
            let scale = GetDpiForSystem().max(96) as f32 / 96.;
            let width = (540. * scale) as i32;
            let height = (390. * scale) as i32;
            let mut monitor: MONITORINFO = zeroed();
            monitor.cbSize = size_of::<MONITORINFO>() as u32;
            let work = if GetMonitorInfoW(
                MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            ) != 0
            {
                monitor.rcWork
            } else {
                RECT {
                    left: 0,
                    top: 0,
                    right: GetSystemMetrics(SM_CXSCREEN),
                    bottom: GetSystemMetrics(SM_CYSCREEN),
                }
            };
            let width = width.min(work.right - work.left);
            let height = height.min(work.bottom - work.top);
            let x = (point.x + 16).clamp(work.left, (work.right - width).max(work.left));
            let y = (point.y + 20).clamp(work.top, (work.bottom - height).max(work.top));
            let mut state = Box::new(RefCell::new(State::new(
                token,
                self.font_family.clone(),
                self.font_size,
            )));
            let pointer = &mut *state as *mut RefCell<State>;
            let window = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class.as_ptr(),
                wide("FluentKey · 中文翻译").as_ptr(),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_CLIPCHILDREN,
                x,
                y,
                width,
                height,
                null_mut(),
                null_mut(),
                module,
                pointer as *const _,
            );
            ensure!(!window.is_null(), "无法创建中文翻译悬浮窗");
            state.borrow_mut().owned = true;
            let _ = Box::into_raw(state);
            self.window = window;
            ACTIVE_WINDOW.store(window as isize, Ordering::SeqCst);
            // The cursor may be on a monitor with a different DPI from the
            // system default. Refit using the actual new window's DPI.
            let actual_scale = GetDpiForWindow(window).max(96) as f32 / 96.;
            let actual_width = (540. * actual_scale) as i32;
            let actual_height = (390. * actual_scale) as i32;
            let actual_width = actual_width.min(work.right - work.left);
            let actual_height = actual_height.min(work.bottom - work.top);
            let x = (point.x + 16).clamp(work.left, (work.right - actual_width).max(work.left));
            let y = (point.y + 20).clamp(work.top, (work.bottom - actual_height).max(work.top));
            SetWindowPos(
                window,
                HWND_TOPMOST,
                x,
                y,
                actual_width,
                actual_height,
                SWP_NOACTIVATE,
            );
            ShowWindow(window, SW_SHOWNOACTIVATE);
        }
        Ok(())
    }
    pub fn set_source(&mut self, source: &str) {
        if self.current() {
            unsafe {
                let cell =
                    &*(GetWindowLongPtrW(self.window, GWLP_USERDATA) as *const RefCell<State>);
                let mut state = cell.borrow_mut();
                state.source = source.to_owned();
                EnableWindow(state.speak, i32::from(!source.trim().is_empty()));
            }
        }
    }
    /// A dismissed loading window stays dismissed when the network returns.
    pub fn finish(&mut self, token: u64, result: Result<&str, &str>) -> bool {
        if !self.current() {
            return false;
        }
        unsafe {
            let cell = &*(GetWindowLongPtrW(self.window, GWLP_USERDATA) as *const RefCell<State>);
            let mut state = cell.borrow_mut();
            if state.token != token {
                return false;
            }
            let (body, status, is_err) = match result {
                Ok(text) => {
                    state.text = text.to_owned();
                    (text, "", false)
                }
                Err(error) => {
                    state.text.clear();
                    (error, "翻译失败", true)
                }
            };
            state.status_error = is_err;
            let (body_window, status_window, copy, enabled, fam, sz) = (
                state.body,
                state.status,
                state.copy,
                !state.text.is_empty(),
                state.font_family.clone(),
                state.font_size as i32,
            );
            drop(state);
            if is_err {
                crate::richedit::set_plain_text(body_window, body, &fam, sz);
            } else {
                crate::richedit::set_markdown(body_window, body, &fam, sz);
            }
            SetWindowTextW(status_window, wide(status).as_ptr());
            ShowWindow(
                status_window,
                if status.is_empty() {
                    SW_HIDE
                } else {
                    SW_SHOWNOACTIVATE
                },
            );
            cell.borrow().layout(self.window);
            EnableWindow(copy, i32::from(enabled));
        }
        true
    }
}
impl Drop for TranslationPopup {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_edit_newlines_preserve_paragraphs_without_doubling_crlf() {
        assert_eq!(native_lines("第一段\n\n第二段"), "第一段\r\n\r\n第二段");
        assert_eq!(native_lines("第一段\r\n第二段"), "第一段\r\n第二段");
    }
    // Optional visual QA artifact of this test's own window, never another app.
    fn snapshot(window: HWND) {
        let Some(path) = std::env::var_os("FLUENTKEY_POPUP_SNAPSHOT") else {
            return;
        };
        unsafe {
            RedrawWindow(
                window,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
            );
            let mut rect: RECT = zeroed();
            GetClientRect(window, &mut rect);
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            let dc = GetDC(window);
            let memory = CreateCompatibleDC(dc);
            let bitmap = CreateCompatibleBitmap(dc, width, height);
            let old = SelectObject(memory, bitmap);
            BitBlt(memory, 0, 0, width, height, dc, 0, 0, SRCCOPY);
            SelectObject(memory, old);
            let mut info: BITMAPINFO = zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..zeroed()
            };
            let mut pixels = vec![0u8; (width * height * 4) as usize];
            let rows = GetDIBits(
                memory,
                bitmap,
                0,
                height as u32,
                pixels.as_mut_ptr() as *mut _,
                &mut info,
                DIB_RGB_COLORS,
            );
            DeleteObject(bitmap);
            DeleteDC(memory);
            ReleaseDC(window, dc);
            assert_ne!(rows, 0);
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"BM");
            bytes.extend_from_slice(&(54 + pixels.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&[0u8; 4]);
            bytes.extend_from_slice(&54u32.to_le_bytes());
            bytes.extend_from_slice(std::slice::from_raw_parts(
                &info.bmiHeader as *const _ as *const u8,
                40,
            ));
            bytes.extend_from_slice(&pixels);
            std::fs::write(path, bytes).unwrap();
        }
    }
    #[test]
    fn click_hit_testing_handles_negative_monitor_coordinates() {
        let rect = RECT {
            left: -600,
            top: 100,
            right: -100,
            bottom: 500,
        };
        assert!(inside(&rect, POINT { x: -599, y: 101 }));
        assert!(!inside(&rect, POINT { x: -100, y: 300 }));
        assert!(!inside(&rect, POINT { x: -610, y: 300 }));
    }
    #[test]
    #[ignore = "Creates a native floating window; requires interactive Windows desktop"]
    fn native_scrollbar_tracks_content_and_window_size() {
        unsafe fn visible(popup: &TranslationPopup) -> bool {
            let mut msg: MSG = zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let cell = &*(GetWindowLongPtrW(popup.window, GWLP_USERDATA) as *const RefCell<State>);
            GetWindowLongPtrW(cell.borrow().body, GWL_STYLE) as u32 & WS_VSCROLL != 0
        }
        let mut popup = TranslationPopup::default();
        popup.loading(70, false).unwrap();
        assert!(popup.finish(70, Ok("eligible\n/ˈelɪdʒəbəl/\n\n有资格的；合适的")));
        assert!(!unsafe { visible(&popup) });
        let long = "A long sentence that should wrap in the translation window. ".repeat(180);
        assert!(popup.finish(70, Ok(&long)));
        assert!(unsafe { visible(&popup) });
        assert!(popup.finish(70, Ok(&"line\n".repeat(12))));
        unsafe {
            SetWindowPos(
                popup.window,
                null_mut(),
                0,
                0,
                700,
                280,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            assert!(visible(&popup));
            SetWindowPos(
                popup.window,
                null_mut(),
                0,
                0,
                700,
                1200,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            assert!(!visible(&popup));
        }
        assert!(popup.finish(70, Ok("short")));
        assert!(!unsafe { visible(&popup) });
        popup.close();
    }
    #[test]
    #[ignore = "Creates a native floating window; requires interactive Windows desktop"]
    fn native_popup_dismissal_and_completion_lifecycle() {
        fn pump() {
            unsafe {
                let mut msg: MSG = zeroed();
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        const RESULT: &str = "请帮忙检查这次部署。\n\n如果发现问题，请补充日志和复现步骤。";
        let _clipboard = crate::platform::preserve_clipboard_for_test(RESULT).unwrap();
        let mut popup = TranslationPopup::default();
        popup.loading(7, true).unwrap();
        assert!(!popup.finish(6, Ok("stale")));
        assert!(popup.finish(7, Ok(RESULT)));
        popup.set_source("Please check the deployment.");
        unsafe {
            let cell = &*(GetWindowLongPtrW(popup.window, GWLP_USERDATA) as *const RefCell<State>);
            assert_eq!(cell.borrow().source, "Please check the deployment.");
        }
        unsafe {
            let cell = &*(GetWindowLongPtrW(popup.window, GWLP_USERDATA) as *const RefCell<State>);
            let body = cell.borrow().body;
            let mut buffer = [0u16; 256];
            let length = GetWindowTextW(body, buffer.as_mut_ptr(), buffer.len() as i32);
            assert_eq!(
                String::from_utf16_lossy(&buffer[..length as usize]),
                native_lines(RESULT)
            );
        }
        snapshot(popup.window);
        unsafe {
            SendMessageW(popup.window, WM_COMMAND, COPY, 0);
        }
        let copied = arboard::Clipboard::new().unwrap().get_text().unwrap();
        assert_eq!(copied.replace("\r\n", "\n"), RESULT);
        let mut rect: RECT = unsafe { zeroed() };
        unsafe {
            GetWindowRect(popup.window, &mut rect);
        }
        mouse_down(POINT {
            x: rect.left + 10,
            y: rect.top + 10,
        });
        pump();
        assert!(popup.current());
        mouse_down(POINT {
            x: rect.right + 1,
            y: rect.top + 10,
        });
        pump();
        assert!(!popup.current());
        assert!(!popup.finish(7, Ok("must not reopen")));
        popup.loading(8, false).unwrap();
        mouse_down(POINT {
            x: rect.right + 200,
            y: rect.top + 10,
        });
        pump();
        assert!(popup.current());
        popup.close();
    }
    #[test]
    #[ignore = "Creates a native floating window; requires interactive Windows desktop"]
    fn enlarging_window_resizes_body_and_footer_controls() {
        let mut popup = TranslationPopup::default();
        popup.loading(71, false).unwrap();
        let long = "A long paragraph that wraps in the translation popup. ".repeat(40);
        assert!(popup.finish(71, Ok(&long)));
        unsafe {
            let cell = &*(GetWindowLongPtrW(popup.window, GWLP_USERDATA) as *const RefCell<State>);
            let (body, close) = {
                let state = cell.borrow();
                (state.body, state.close)
            };
            let mut before_body: RECT = zeroed();
            let mut before_close: RECT = zeroed();
            GetWindowRect(body, &mut before_body);
            GetWindowRect(close, &mut before_close);

            SendMessageW(popup.window, WM_ENTERSIZEMOVE, 0, 0);
            assert!(cell.try_borrow_mut().is_ok());
            SetWindowPos(
                popup.window,
                null_mut(),
                0,
                0,
                920,
                720,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            SendMessageW(popup.window, WM_EXITSIZEMOVE, 0, 0);

            let mut after_body: RECT = zeroed();
            let mut after_close: RECT = zeroed();
            GetWindowRect(body, &mut after_body);
            GetWindowRect(close, &mut after_close);

            assert!(after_body.right - after_body.left > before_body.right - before_body.left);
            assert!(after_body.bottom - after_body.top > before_body.bottom - before_body.top);
            assert!(after_close.left > before_close.left);
            assert!(after_close.top > before_close.top);
        }
        popup.close();
    }
    #[test]
    fn pin_labels_and_footer_hints_reflect_state() {
        assert_eq!(pin_label(false), "📌 置顶");
        assert_eq!(pin_label(true), "📌 已置顶");
        assert_eq!(footer_hint(true, true), "已置顶 · 不自动关闭");
        assert_eq!(footer_hint(true, false), "已置顶 · 不自动关闭");
        assert_eq!(footer_hint(false, true), "点击窗外自动关闭");
        assert_eq!(footer_hint(false, false), "自动关闭已关闭");
    }
    #[test]
    #[ignore = "Creates a native floating window; requires interactive Windows desktop"]
    fn pinning_prevents_outside_click_close_and_toggles_topmost() {
        fn pump() {
            unsafe {
                let mut msg: MSG = zeroed();
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        let mut popup = TranslationPopup::default();
        popup.loading(72, true).unwrap();
        let mut rect: RECT = unsafe { zeroed() };
        unsafe {
            GetWindowRect(popup.window, &mut rect);
            SendMessageW(popup.window, WM_COMMAND, PIN, 0);
        }
        pump();
        unsafe {
            let ex_style = GetWindowLongPtrW(popup.window, GWL_EXSTYLE) as u32;
            assert_ne!(ex_style & WS_EX_TOPMOST, 0);
        }
        mouse_down(POINT {
            x: rect.right + 50,
            y: rect.top + 10,
        });
        pump();
        assert!(popup.current());

        unsafe {
            SendMessageW(popup.window, WM_COMMAND, PIN, 0);
        }
        pump();
        unsafe {
            let ex_style = GetWindowLongPtrW(popup.window, GWL_EXSTYLE) as u32;
            assert_eq!(ex_style & WS_EX_TOPMOST, 0);
        }
        mouse_down(POINT {
            x: rect.right + 50,
            y: rect.top + 10,
        });
        pump();
        assert!(!popup.current());
    }
}
