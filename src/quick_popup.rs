//! Native quick-translate popup window with auto-debounced bidirectional translation.
use anyhow::{ensure, Result};
use std::{
    cell::RefCell,
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    rc::Rc,
    sync::atomic::{AtomicBool, AtomicIsize, Ordering},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Controls::{SetWindowTheme, ShowScrollBar, EM_GETLINECOUNT, EM_GETRECT, EM_SETSEL},
        HiDpi::{GetDpiForSystem, GetDpiForWindow},
        Input::KeyboardAndMouse::{EnableWindow, GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE, VK_RETURN},
        WindowsAndMessaging::*,
    },
};

const COPY: usize = 2001;
const CLOSE: usize = 2002;
const CLEAR: usize = 2003;
const HEADING: i32 = 2004;
const STATUS_CTRL: i32 = 2005;
const INPUT_EDIT: i32 = 2006;
const OUTPUT_LABEL: i32 = 2007;
const OUTPUT_EDIT: i32 = 2008;
const FOOTER_CTRL: i32 = 2009;
const PIN: usize = 2010;

const EN_CHANGE_CODE: usize = 0x0300;
const TIMER_COPY_RESET: usize = 1;
const TIMER_DEBOUNCE: usize = 2;
const DEBOUNCE_MS: u32 = 1500;

const UPDATE_SCROLLBAR: u32 = WM_APP + 41;
const OUTSIDE_CLICK: u32 = WM_APP + 42;
const TRIGGER_NOW: u32 = WM_APP + 43;
const RESET_DEBOUNCE: u32 = WM_APP + 44;
const IME_STATE: u32 = WM_APP + 45;

const WM_IME_STARTCOMPOSITION_MSG: u32 = 0x010D;
const WM_IME_ENDCOMPOSITION_MSG: u32 = 0x010E;
const WM_IME_COMPOSITION_MSG: u32 = 0x010F;
const WM_PASTE_MSG: u32 = 0x0302;
const EM_REPLACESEL_MSG: u32 = 0x00C2;

static ACTIVE_WINDOW: AtomicIsize = AtomicIsize::new(0);
static AUTO_CLOSE: AtomicBool = AtomicBool::new(true);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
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
fn footer_hint(pinned: bool) -> &'static str {
    if pinned {
        "已置顶 · 不自动关闭 · Ctrl+Enter 立即"
    } else {
        "停顿 1.5 秒自动翻译 · Ctrl+Enter 立即"
    }
}
fn pin_label(pinned: bool) -> &'static str {
    if pinned {
        "📌 已置顶"
    } else {
        "📌 置顶"
    }
}
unsafe fn read_window_text(hwnd: HWND) -> String {
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len + 1) as usize];
    let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    String::from_utf16_lossy(&buf[..copied.max(0) as usize])
}

pub unsafe fn close_active() {
    let window = ACTIVE_WINDOW.load(Ordering::SeqCst) as HWND;
    if !window.is_null() {
        DestroyWindow(window);
    }
}

/// Called by the existing mouse hook. Never changes focus or blocks on UI work.
pub fn mouse_down(point: POINT) {
    let window = ACTIVE_WINDOW.load(Ordering::SeqCst) as HWND;
    if window.is_null() || !AUTO_CLOSE.load(Ordering::SeqCst) {
        return;
    }
    unsafe {
        PostMessageW(window, OUTSIDE_CLICK, point.x as usize, point.y as isize);
    }
}

type TranslateCallback = Rc<dyn Fn(u64, String)>;

struct State {
    token: u64,
    owned: bool,
    pinned: bool,
    on_translate: TranslateCallback,
    last_sent: String,
    output_text: String,
    heading: HWND,
    pin: HWND,
    status: HWND,
    input: HWND,
    output_label: HWND,
    output: HWND,
    clear: HWND,
    copy: HWND,
    close: HWND,
    footer: HWND,
    status_error: bool,
    ime_composing: bool,
    mouse_hook: Option<crate::platform::HookGuard>,
    font: HFONT,
    input_font: HFONT,
    font_family: String,
    font_size: u32,
    scale: f32,
}

impl State {
    fn new(on_translate: TranslateCallback, font_family: String, font_size: u32) -> Self {
        Self {
            token: 0,
            owned: false,
            pinned: false,
            on_translate,
            last_sent: String::new(),
            output_text: String::new(),
            heading: null_mut(),
            pin: null_mut(),
            status: null_mut(),
            input: null_mut(),
            output_label: null_mut(),
            output: null_mut(),
            clear: null_mut(),
            copy: null_mut(),
            close: null_mut(),
            footer: null_mut(),
            status_error: false,
            ime_composing: false,
            mouse_hook: None,
            font: null_mut(),
            input_font: null_mut(),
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
                self.output_label,
                self.clear,
                self.copy,
                self.close,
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
        self.apply_input_font();
    }
    unsafe fn apply_input_font(&mut self) {
        let height = -((self.font_size.clamp(8, 24) as f32) * (96.0 / 72.0) * self.scale).round()
            as i32;
        let input_font = CreateFontW(
            height,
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
            wide(&self.font_family).as_ptr(),
        );
        if !input_font.is_null() {
            if !self.input.is_null() {
                SendMessageW(self.input, WM_SETFONT, input_font as usize, 1);
            }
            if !self.input_font.is_null() {
                DeleteObject(self.input_font);
            }
            self.input_font = input_font;
        }
    }
    unsafe fn update_scrollbar(&self, edit: HWND) {
        if edit == self.output {
            crate::richedit::update_scrollbar(edit, self.font);
            return;
        }
        ShowScrollBar(edit, SB_VERT, 0);
        let mut rect: RECT = zeroed();
        SendMessageW(edit, EM_GETRECT, 0, &mut rect as *mut _ as isize);
        let dc = GetDC(edit);
        if dc.is_null() {
            return;
        }
        let measure_font = if !self.input_font.is_null() {
            self.input_font
        } else {
            self.font
        };
        let old = SelectObject(dc, measure_font);
        let mut metrics: TEXTMETRICW = zeroed();
        let measured = GetTextMetricsW(dc, &mut metrics);
        SelectObject(dc, old);
        ReleaseDC(edit, dc);
        if measured != 0 {
            let lines = SendMessageW(edit, EM_GETLINECOUNT, 0, 0) as i64;
            let overflow = lines * i64::from(metrics.tmHeight) > i64::from(rect.bottom - rect.top);
            ShowScrollBar(edit, SB_VERT, i32::from(overflow));
        }
    }
    unsafe fn layout(&self, window: HWND) {
        let mut rect: RECT = zeroed();
        GetClientRect(window, &mut rect);
        let w = rect.right;
        let h = rect.bottom;
        let p = self.px(18);
        let cw = (w - 2 * p).max(self.px(100));
        let pin_w = self.px(88);

        let input_top = self.px(66);
        let bottom_bar_h = self.px(54);
        let middle_gap = self.px(32);
        let usable_h = (h - input_top - bottom_bar_h - middle_gap).max(self.px(100));
        let input_h = ((usable_h as f32) * 0.40).round() as i32;
        let output_h = (usable_h - input_h).max(self.px(50));

        let label_top = input_top + input_h + self.px(8);
        let output_top = label_top + self.px(22);
        let bottom = h - self.px(42);

        place_children(&[
            (
                self.heading,
                p,
                self.px(14),
                (cw - pin_w - self.px(8)).max(self.px(100)),
                self.px(24),
            ),
            (self.pin, w - p - pin_w, self.px(12), pin_w, self.px(26)),
            (self.status, p, self.px(40), cw, self.px(20)),
            (self.input, p, input_top, cw, input_h),
            (self.output_label, p, label_top, cw, self.px(20)),
            (self.output, p, output_top, cw, output_h),
            (
                self.footer,
                p,
                bottom + self.px(5),
                (w - 2 * p - self.px(292)).max(self.px(80)),
                self.px(22),
            ),
            (
                self.clear,
                w - p - self.px(282),
                bottom,
                self.px(72),
                self.px(30),
            ),
            (
                self.copy,
                w - p - self.px(200),
                bottom,
                self.px(110),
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
            if !self.input_font.is_null() {
                DeleteObject(self.input_font);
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

thread_local! {
    static ORIGINAL_OUTPUT_PROC: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

unsafe extern "system" fn output_subclass_proc(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    if message == WM_KEYDOWN && w == VK_ESCAPE as usize {
        PostMessageW(GetParent(hwnd), WM_CLOSE, 0, 0);
        return 0;
    }
    let orig = ORIGINAL_OUTPUT_PROC.with(|c| c.get());
    if orig != 0 {
        let proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
            std::mem::transmute(orig);
        CallWindowProcW(Some(proc), hwnd, message, w, l)
    } else {
        DefWindowProcW(hwnd, message, w, l)
    }
}

unsafe fn install_output_subclass(output: HWND) {
    let prev = SetWindowLongPtrW(
        output,
        GWLP_WNDPROC,
        output_subclass_proc as *const () as isize,
    );
    ORIGINAL_OUTPUT_PROC.with(|c| c.set(prev));
}

unsafe extern "system" fn edit_subclass_proc(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    if GetDlgCtrlID(hwnd) == INPUT_EDIT {
        match message {
            WM_IME_STARTCOMPOSITION_MSG => {
                PostMessageW(GetParent(hwnd), IME_STATE, 1, 0);
            }
            WM_IME_ENDCOMPOSITION_MSG => {
                PostMessageW(GetParent(hwnd), IME_STATE, 0, 0);
            }
            WM_IME_COMPOSITION_MSG => {
                PostMessageW(GetParent(hwnd), RESET_DEBOUNCE, 0, 0);
            }
            WM_PASTE_MSG => {
                if let Some(md) = crate::platform::read_clipboard_markdown() {
                    let text = wide(&native_lines(&md));
                    SendMessageW(hwnd, EM_REPLACESEL_MSG, 1, text.as_ptr() as isize);
                    return 0;
                }
            }
            _ => {}
        }
    }
    if message == WM_KEYDOWN {
        if w == VK_ESCAPE as usize {
            PostMessageW(GetParent(hwnd), WM_CLOSE, 0, 0);
            return 0;
        }
        let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
        if ctrl && w == VK_RETURN as usize && GetDlgCtrlID(hwnd) == INPUT_EDIT {
            PostMessageW(GetParent(hwnd), TRIGGER_NOW, 0, 0);
            return 0;
        }
        if ctrl && w == b'A' as usize {
            SendMessageW(hwnd, EM_SETSEL, 0, -1);
            return 0;
        }
        if GetDlgCtrlID(hwnd) == INPUT_EDIT {
            PostMessageW(GetParent(hwnd), RESET_DEBOUNCE, 0, 0);
        }
    }
    let orig = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if orig != 0 {
        let proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
            std::mem::transmute(orig);
        CallWindowProcW(Some(proc), hwnd, message, w, l)
    } else {
        DefWindowProcW(hwnd, message, w, l)
    }
}

unsafe fn install_edit_subclass(edit: HWND) {
    let prev = SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_subclass_proc as *const () as isize);
    SetWindowLongPtrW(edit, GWLP_USERDATA, prev);
}

unsafe fn trigger_translation(window: HWND, cell: &RefCell<State>, force: bool) {
    let (input_hwnd, status_hwnd, output_hwnd, copy_hwnd) = {
        let s = cell.borrow();
        (s.input, s.status, s.output, s.copy)
    };
    let raw = read_window_text(input_hwnd);
    let trimmed = raw.trim().to_owned();
    if trimmed.is_empty() {
        let mut s = cell.borrow_mut();
        s.token = s.token.wrapping_add(1);
        s.last_sent.clear();
        s.output_text.clear();
        s.status_error = false;
        drop(s);
        SetWindowTextW(
            status_hwnd,
            wide("输入外语译为中文 · 含中文译为英文").as_ptr(),
        );
        crate::richedit::set_plain_text(
            output_hwnd,
            "",
            crate::config::DEFAULT_POPUP_FONT_FAMILY,
            crate::config::DEFAULT_POPUP_FONT_SIZE as i32,
        );
        EnableWindow(copy_hwnd, 0);
        return;
    }
    let (token, callback, dir_label) = {
        let mut s = cell.borrow_mut();
        if !force && trimmed == s.last_sent {
            return;
        }
        s.last_sent = trimmed.clone();
        s.token = s.token.wrapping_add(1);
        s.status_error = false;
        let dir = if crate::api::contains_chinese(&trimmed) {
            "中文 → 英文"
        } else {
            "外语 → 中文"
        };
        (s.token, s.on_translate.clone(), dir)
    };
    SetWindowTextW(
        status_hwnd,
        wide(&format!("正在翻译（{dir_label}）…")).as_ptr(),
    );
    InvalidateRect(status_hwnd, null(), 1);
    let _ = window;
    callback(token, trimmed);
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        let create = &*(l as *const CREATESTRUCTW);
        SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize);
        return 1;
    }
    if message == WM_ERASEBKGND || message == WM_CTLCOLORSTATIC || message == WM_CTLCOLOREDIT {
        let dc = w as HDC;
        if message == WM_ERASEBKGND {
            SetDCBrushColor(dc, rgb(17, 24, 32));
            let brush = GetStockObject(DC_BRUSH) as HBRUSH;
            let mut rect = zeroed();
            GetClientRect(window, &mut rect);
            FillRect(dc, &rect, brush);
            return 1;
        }
        let ctrl_id = GetDlgCtrlID(l as HWND);
        if ctrl_id == INPUT_EDIT || ctrl_id == OUTPUT_EDIT {
            SetBkColor(dc, rgb(13, 20, 28));
            SetDCBrushColor(dc, rgb(13, 20, 28));
            SetTextColor(dc, rgb(229, 236, 242));
            return GetStockObject(DC_BRUSH) as LRESULT;
        }
        SetBkColor(dc, rgb(17, 24, 32));
        SetDCBrushColor(dc, rgb(17, 24, 32));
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
        } else if ctrl_id == OUTPUT_LABEL || ctrl_id == FOOTER_CTRL {
            rgb(135, 153, 173)
        } else {
            rgb(229, 236, 242)
        };
        SetTextColor(dc, color);
        return GetStockObject(DC_BRUSH) as LRESULT;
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
    if (message == WM_COMMAND && (w & 0xffff) == CLOSE && (w >> 16) == 0)
        || (message == WM_KEYDOWN && w == VK_ESCAPE as usize)
    {
        PostMessageW(window, WM_CLOSE, 0, 0);
        return 0;
    }
    if message == TRIGGER_NOW {
        KillTimer(window, TIMER_DEBOUNCE);
        trigger_translation(window, cell, true);
        return 0;
    }
    if message == RESET_DEBOUNCE {
        if let Ok(state) = cell.try_borrow() {
            if GetWindowTextLengthW(state.input) > 0 {
                SetTimer(window, TIMER_DEBOUNCE, DEBOUNCE_MS, None);
            }
        }
        return 0;
    }
    if message == IME_STATE {
        if let Ok(mut state) = cell.try_borrow_mut() {
            state.ime_composing = w != 0;
            if !state.ime_composing && GetWindowTextLengthW(state.input) > 0 {
                SetTimer(window, TIMER_DEBOUNCE, DEBOUNCE_MS, None);
            }
        }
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
                "FluentKey · 随手翻译",
                0,
                HEADING as usize,
            );
            state.pin = child(window, "BUTTON", pin_label(false), WS_TABSTOP, PIN);
            state.status = child(
                window,
                "STATIC",
                "输入外语译为中文 · 含中文译为英文",
                0,
                STATUS_CTRL as usize,
            );
            state.input = child(
                window,
                "EDIT",
                "",
                WS_BORDER
                    | WS_VSCROLL
                    | WS_TABSTOP
                    | ES_MULTILINE as u32
                    | ES_AUTOVSCROLL as u32
                    | ES_WANTRETURN as u32,
                INPUT_EDIT as usize,
            );
            state.output_label = child(
                window,
                "STATIC",
                "翻译结果",
                0,
                OUTPUT_LABEL as usize,
            );
            state.output = crate::richedit::create_readonly(
                window,
                "",
                WS_BORDER,
                OUTPUT_EDIT as usize,
                rgb(13, 20, 28),
                &state.font_family,
                state.font_size as i32,
            );
            state.clear = child(window, "BUTTON", "清空", WS_TABSTOP, CLEAR);
            state.copy = child(window, "BUTTON", "复制译文", WS_TABSTOP, COPY);
            state.close = child(window, "BUTTON", "关闭", WS_TABSTOP, CLOSE);
            state.footer = child(
                window,
                "STATIC",
                footer_hint(state.pinned),
                0,
                FOOTER_CTRL as usize,
            );
            if [
                state.heading,
                state.pin,
                state.status,
                state.input,
                state.output_label,
                state.output,
                state.clear,
                state.copy,
                state.close,
                state.footer,
            ]
            .iter()
            .any(|h| h.is_null())
            {
                return -1;
            }
            install_edit_subclass(state.input);
            install_output_subclass(state.output);
            EnableWindow(state.copy, 0);
            state.sync_mouse_hook();
            state.font(window);
            let theme = wide("DarkMode_Explorer");
            for control in [
                state.pin,
                state.input,
                state.output,
                state.clear,
                state.copy,
                state.close,
            ] {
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
                state.update_scrollbar(state.input);
                state.update_scrollbar(state.output);
            }
            0
        }
        WM_TIMER => {
            if w == TIMER_DEBOUNCE {
                KillTimer(window, TIMER_DEBOUNCE);
                let composing = cell.try_borrow().map_or(true, |s| s.ime_composing);
                if composing {
                    return 0;
                }
                trigger_translation(window, cell, false);
                return 0;
            }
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
                    x: state.px(460),
                    y: state.px(360),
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
            let id = w & 0xffff;
            let code = (w >> 16) & 0xffff;
            if id == INPUT_EDIT as usize && code == EN_CHANGE_CODE {
                let input_hwnd = state.input;
                let status_hwnd = state.status;
                let output_hwnd = state.output;
                let copy_hwnd = state.copy;
                let text = read_window_text(input_hwnd);
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    KillTimer(window, TIMER_DEBOUNCE);
                    state.token = state.token.wrapping_add(1);
                    state.last_sent.clear();
                    state.output_text.clear();
                    state.status_error = false;
                    drop(state);
                    SetWindowTextW(
                        status_hwnd,
                        wide("输入外语译为中文 · 含中文译为英文").as_ptr(),
                    );
                    crate::richedit::set_plain_text(
                        output_hwnd,
                        "",
                        crate::config::DEFAULT_POPUP_FONT_FAMILY,
                        crate::config::DEFAULT_POPUP_FONT_SIZE as i32,
                    );
                    EnableWindow(copy_hwnd, 0);
                } else {
                    let dir = if crate::api::contains_chinese(trimmed) {
                        "中文 → 英文"
                    } else {
                        "外语 → 中文"
                    };
                    state.status_error = false;
                    drop(state);
                    SetWindowTextW(
                        status_hwnd,
                        wide(&format!("输入中，停顿 1.5 秒后自动翻译（{dir}）…")).as_ptr(),
                    );
                    SetTimer(window, TIMER_DEBOUNCE, DEBOUNCE_MS, None);
                }
                PostMessageW(window, UPDATE_SCROLLBAR, 0, 0);
                return 0;
            }
            if code != 0 {
                return 0;
            }
            match id {
                PIN => {
                    state.pinned = !state.pinned;
                    state.sync_mouse_hook();
                    let pinned = state.pinned;
                    let (pin_hwnd, footer_hwnd) = (state.pin, state.footer);
                    drop(state);
                    SetWindowTextW(pin_hwnd, wide(pin_label(pinned)).as_ptr());
                    SetWindowTextW(footer_hwnd, wide(footer_hint(pinned)).as_ptr());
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
                CLEAR => {
                    KillTimer(window, TIMER_DEBOUNCE);
                    state.token = state.token.wrapping_add(1);
                    state.last_sent.clear();
                    state.output_text.clear();
                    state.status_error = false;
                    let (input_hwnd, output_hwnd, status_hwnd, copy_hwnd) =
                        (state.input, state.output, state.status, state.copy);
                    drop(state);
                    SetWindowTextW(input_hwnd, wide("").as_ptr());
                    crate::richedit::set_plain_text(
                        output_hwnd,
                        "",
                        crate::config::DEFAULT_POPUP_FONT_FAMILY,
                        crate::config::DEFAULT_POPUP_FONT_SIZE as i32,
                    );
                    SetWindowTextW(
                        status_hwnd,
                        wide("输入外语译为中文 · 含中文译为英文").as_ptr(),
                    );
                    EnableWindow(copy_hwnd, 0);
                    SetFocus(input_hwnd);
                }
                COPY if !state.output_text.is_empty() => {
                    let copied =
                        crate::platform::copy_markdown_to_clipboard(&state.output_text).is_ok();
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

pub struct QuickTranslatePopup {
    window: HWND,
    font_family: String,
    font_size: u32,
}

impl Default for QuickTranslatePopup {
    fn default() -> Self {
        Self {
            window: null_mut(),
            font_family: crate::config::DEFAULT_POPUP_FONT_FAMILY.into(),
            font_size: crate::config::DEFAULT_POPUP_FONT_SIZE,
        }
    }
}

impl QuickTranslatePopup {
    pub fn current(&self) -> bool {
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
                cell.borrow_mut().sync_mouse_hook();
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
                let (output, text, is_err, fam, sz) = {
                    let mut s = cell.borrow_mut();
                    s.font_family = self.font_family.clone();
                    s.font_size = self.font_size;
                    s.apply_input_font();
                    (
                        s.output,
                        s.output_text.clone(),
                        s.status_error,
                        s.font_family.clone(),
                        s.font_size as i32,
                    )
                };
                if !text.is_empty() {
                    if is_err {
                        crate::richedit::set_plain_text(output, &text, &fam, sz);
                    } else {
                        crate::richedit::set_markdown(output, &text, &fam, sz);
                    }
                }
                PostMessageW(self.window, UPDATE_SCROLLBAR, 0, 0);
            }
        }
    }
    pub fn open(
        &mut self,
        auto_close: bool,
        on_translate: impl Fn(u64, String) + 'static,
    ) -> Result<()> {
        AUTO_CLOSE.store(auto_close, Ordering::SeqCst);
        if self.current() {
            unsafe {
                let cell =
                    &*(GetWindowLongPtrW(self.window, GWLP_USERDATA) as *const RefCell<State>);
                let input = cell.borrow().input;
                ShowWindow(self.window, SW_SHOW);
                SetForegroundWindow(self.window);
                SetFocus(input);
            }
            return Ok(());
        }
        unsafe {
            let class = wide("FluentKey.QuickTranslatePopup");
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
            let width = (560. * scale) as i32;
            let height = (480. * scale) as i32;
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
            let x = work.left + ((work.right - work.left - width) / 2).max(0);
            let y = work.top + ((work.bottom - work.top - height) / 2).max(0);
            let mut state = Box::new(RefCell::new(State::new(
                Rc::new(on_translate),
                self.font_family.clone(),
                self.font_size,
            )));
            let pointer = &mut *state as *mut RefCell<State>;
            let window = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class.as_ptr(),
                wide("FluentKey · 随手翻译").as_ptr(),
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
            ensure!(!window.is_null(), "无法创建随手翻译悬浮窗");
            state.borrow_mut().owned = true;
            let input_hwnd = state.borrow().input;
            let _ = Box::into_raw(state);
            self.window = window;
            ACTIVE_WINDOW.store(window as isize, Ordering::SeqCst);
            let actual_scale = GetDpiForWindow(window).max(96) as f32 / 96.;
            let actual_width = (560. * actual_scale) as i32;
            let actual_height = (480. * actual_scale) as i32;
            let actual_width = actual_width.min(work.right - work.left);
            let actual_height = actual_height.min(work.bottom - work.top);
            let x = work.left + ((work.right - work.left - actual_width) / 2).max(0);
            let y = work.top + ((work.bottom - work.top - actual_height) / 2).max(0);
            SetWindowPos(
                window,
                HWND_TOPMOST,
                x,
                y,
                actual_width,
                actual_height,
                0,
            );
            ShowWindow(window, SW_SHOW);
            SetForegroundWindow(window);
            SetFocus(input_hwnd);
        }
        Ok(())
    }
    pub fn finish(&mut self, token: u64, to_english: bool, result: Result<&str, &str>) -> bool {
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
                    state.output_text = text.to_owned();
                    let label = if to_english {
                        "已翻译为英文"
                    } else {
                        "已翻译为中文"
                    };
                    (text, label, false)
                }
                Err(error) => {
                    state.output_text.clear();
                    (error, "翻译失败", true)
                }
            };
            state.status_error = is_err;
            let (output_hwnd, status_hwnd, copy_hwnd, enabled, fam, sz) = (
                state.output,
                state.status,
                state.copy,
                !state.output_text.is_empty(),
                state.font_family.clone(),
                state.font_size as i32,
            );
            drop(state);
            if is_err {
                crate::richedit::set_plain_text(output_hwnd, body, &fam, sz);
            } else {
                crate::richedit::set_markdown(output_hwnd, body, &fam, sz);
            }
            SetWindowTextW(status_hwnd, wide(status).as_ptr());
            InvalidateRect(status_hwnd, null(), 1);
            PostMessageW(self.window, UPDATE_SCROLLBAR, 0, 0);
            EnableWindow(copy_hwnd, i32::from(enabled));
        }
        true
    }
}

impl Drop for QuickTranslatePopup {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_labels_and_footer_hints_reflect_state() {
        assert_eq!(pin_label(false), "📌 置顶");
        assert_eq!(pin_label(true), "📌 已置顶");
        assert_eq!(footer_hint(true), "已置顶 · 不自动关闭 · Ctrl+Enter 立即");
        assert_eq!(footer_hint(false), "停顿 1.5 秒自动翻译 · Ctrl+Enter 立即");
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
        let mut popup = QuickTranslatePopup::default();
        popup.open(true, |_, _| {}).unwrap();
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
