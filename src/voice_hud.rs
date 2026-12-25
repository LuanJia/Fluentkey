//! Non-activating floating capsule HUD shown at the bottom of the screen
//! during push-to-talk voice recording and ASR transcription.
//!
//! Never steals keyboard focus from the target input box, and runs zero timers
//! or repaints when hidden (0% idle CPU).

use std::{
    cell::RefCell,
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicIsize, AtomicU8, Ordering},
        Arc,
    },
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{
        Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE},
        Gdi::*,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::{GetDpiForSystem, GetDpiForWindow},
        WindowsAndMessaging::*,
    },
};

const TIMER_ANIM: usize = 1;
const TIMER_AUTO_HIDE: usize = 2;
const HUD_HEIGHT_LOGICAL: i32 = 46;
const HUD_BOTTOM_MARGIN_LOGICAL: i32 = 54;

static ACTIVE_HUD: AtomicIsize = AtomicIsize::new(0);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

#[derive(Clone)]
enum HudMode {
    Hidden,
    Recording {
        started: Instant,
        level: Arc<AtomicU8>,
        smooth_bars: [f32; 5],
        tick: u32,
    },
    Transcribing {
        started: Instant,
        tick: u32,
    },
    Done {
        text: String,
    },
    Error {
        text: String,
    },
}

struct HudState {
    mode: HudMode,
    font_main: HFONT,
    font_sub: HFONT,
    scale: f32,
}

impl Default for HudState {
    fn default() -> Self {
        Self {
            mode: HudMode::Hidden,
            font_main: null_mut(),
            font_sub: null_mut(),
            scale: 1.0,
        }
    }
}

impl HudState {
    fn px(&self, v: i32) -> i32 {
        (v as f32 * self.scale).round() as i32
    }

    unsafe fn refresh_fonts(&mut self, hwnd: HWND) {
        let dpi = GetDpiForWindow(hwnd);
        let dpi = if dpi == 0 { GetDpiForSystem() } else { dpi };
        self.scale = (dpi.max(96) as f32) / 96.0;
        if !self.font_main.is_null() {
            DeleteObject(self.font_main);
            self.font_main = null_mut();
        }
        if !self.font_sub.is_null() {
            DeleteObject(self.font_sub);
            self.font_sub = null_mut();
        }
        self.font_main = CreateFontW(
            -self.px(14),
            0,
            0,
            0,
            600,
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
        self.font_sub = CreateFontW(
            -self.px(12),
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
    }

    fn desired_width_logical(&self) -> i32 {
        match &self.mode {
            HudMode::Hidden => 260,
            HudMode::Recording { .. } => 286,
            HudMode::Transcribing { .. } => 232,
            HudMode::Done { text } => {
                let chars = text.chars().count().min(28) as i32;
                (100 + chars * 11).clamp(200, 380)
            }
            HudMode::Error { text } => {
                let chars = text.chars().count().min(36) as i32;
                (100 + chars * 11).clamp(240, 440)
            }
        }
    }

    unsafe fn paint(&self, hwnd: HWND) {
        let mut ps: PAINTSTRUCT = zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_null() {
            return;
        }
        let mut rc: RECT = zeroed();
        GetClientRect(hwnd, &mut rc);
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        if w <= 0 || h <= 0 {
            EndPaint(hwnd, &ps);
            return;
        }

        // Double-buffer to avoid flicker during 50ms animation ticks.
        let mem_dc = CreateCompatibleDC(hdc);
        let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem_dc, mem_bmp);

        // Background fill
        let bg_brush = CreateSolidBrush(rgb(17, 24, 32));
        FillRect(mem_dc, &rc, bg_brush);
        DeleteObject(bg_brush);

        // Capsule border matching state accent
        let border_color = match &self.mode {
            HudMode::Recording { .. } => rgb(52, 88, 76),
            HudMode::Transcribing { .. } => rgb(55, 86, 128),
            HudMode::Done { .. } => rgb(52, 88, 76),
            HudMode::Error { .. } => rgb(138, 99, 54),
            HudMode::Hidden => rgb(43, 53, 66),
        };
        let border_pen = CreatePen(PS_SOLID, self.px(1).max(1), border_color);
        let null_brush = GetStockObject(NULL_BRUSH);
        let old_pen = SelectObject(mem_dc, border_pen);
        let old_brush = SelectObject(mem_dc, null_brush);
        RoundRect(mem_dc, 0, 0, w, h, h, h);
        SelectObject(mem_dc, old_brush);
        SelectObject(mem_dc, old_pen);
        DeleteObject(border_pen);

        SetBkMode(mem_dc, TRANSPARENT as i32);

        match &self.mode {
            HudMode::Recording {
                started,
                smooth_bars,
                tick,
                ..
            } => {
                // Pulsing recording dot
                let pulse = ((*tick % 20) as i32 - 10).abs();
                let dot_color = if pulse < 5 {
                    rgb(255, 102, 102)
                } else {
                    rgb(235, 76, 76)
                };
                let dot_r = self.px(5);
                let dot_cx = self.px(22);
                let dot_cy = h / 2;
                let dot_brush = CreateSolidBrush(dot_color);
                let dot_pen = CreatePen(PS_SOLID, 1, dot_color);
                let op = SelectObject(mem_dc, dot_pen);
                let ob = SelectObject(mem_dc, dot_brush);
                Ellipse(
                    mem_dc,
                    dot_cx - dot_r,
                    dot_cy - dot_r,
                    dot_cx + dot_r,
                    dot_cy + dot_r,
                );
                SelectObject(mem_dc, ob);
                SelectObject(mem_dc, op);
                DeleteObject(dot_brush);
                DeleteObject(dot_pen);

                // 5 live waveform equalizer bars in Mint
                let bar_w = self.px(3).max(2);
                let bar_gap = self.px(4).max(2);
                let bar_max_h = self.px(22);
                let bar_min_h = self.px(4);
                let start_x = self.px(36);
                let bar_brush = CreateSolidBrush(rgb(114, 232, 190));
                let bar_pen = CreatePen(PS_SOLID, 1, rgb(114, 232, 190));
                let op = SelectObject(mem_dc, bar_pen);
                let ob = SelectObject(mem_dc, bar_brush);
                for (i, &amp) in smooth_bars.iter().enumerate() {
                    let bh = (bar_min_h as f32 + amp * (bar_max_h - bar_min_h) as f32)
                        .round() as i32;
                    let x = start_x + (i as i32) * (bar_w + bar_gap);
                    let y = (h - bh) / 2;
                    RoundRect(mem_dc, x, y, x + bar_w, y + bh, bar_w, bar_w);
                }
                SelectObject(mem_dc, ob);
                SelectObject(mem_dc, op);
                DeleteObject(bar_brush);
                DeleteObject(bar_pen);

                // Timer text ("录音 0:03")
                let secs = started.elapsed().as_secs();
                let main_text = format!("录音 {}:{:02}", secs / 60, secs % 60);
                let mut main_rc = RECT {
                    left: self.px(78),
                    top: 0,
                    right: self.px(164),
                    bottom: h,
                };
                SelectObject(mem_dc, self.font_main);
                SetTextColor(mem_dc, rgb(240, 244, 248));
                let wmain = wide(&main_text);
                DrawTextW(
                    mem_dc,
                    wmain.as_ptr(),
                    (wmain.len() - 1) as i32,
                    &mut main_rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );

                // Hint text ("松开输入 · Esc取消")
                let mut hint_rc = RECT {
                    left: self.px(158),
                    top: 0,
                    right: w - self.px(14),
                    bottom: h,
                };
                SelectObject(mem_dc, self.font_sub);
                SetTextColor(mem_dc, rgb(135, 153, 173));
                let whint = wide("松开输入 · Esc取消");
                DrawTextW(
                    mem_dc,
                    whint.as_ptr(),
                    (whint.len() - 1) as i32,
                    &mut hint_rc,
                    DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
                );
            }
            HudMode::Transcribing { started, tick } => {
                // 3 animated working-blue dots
                let active = (*tick / 4) % 3;
                let cy = h / 2;
                for i in 0..3i32 {
                    let cx = self.px(24 + i * 11);
                    let r = if i as u32 == active {
                        self.px(4)
                    } else {
                        self.px(3)
                    };
                    let color = if i as u32 == active {
                        rgb(120, 176, 255)
                    } else {
                        rgb(68, 92, 122)
                    };
                    let b = CreateSolidBrush(color);
                    let p = CreatePen(PS_SOLID, 1, color);
                    let op = SelectObject(mem_dc, p);
                    let ob = SelectObject(mem_dc, b);
                    Ellipse(mem_dc, cx - r, cy - r, cx + r, cy + r);
                    SelectObject(mem_dc, ob);
                    SelectObject(mem_dc, op);
                    DeleteObject(b);
                    DeleteObject(p);
                }

                let secs = started.elapsed().as_secs();
                let label = if secs >= 1 {
                    format!("正在识别语音… {secs}s")
                } else {
                    "正在识别语音…".into()
                };
                let mut text_rc = RECT {
                    left: self.px(60),
                    top: 0,
                    right: w - self.px(16),
                    bottom: h,
                };
                SelectObject(mem_dc, self.font_main);
                SetTextColor(mem_dc, rgb(186, 214, 255));
                let wlabel = wide(&label);
                DrawTextW(
                    mem_dc,
                    wlabel.as_ptr(),
                    (wlabel.len() - 1) as i32,
                    &mut text_rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
            HudMode::Done { text } => {
                let dot_r = self.px(5);
                let dot_cx = self.px(22);
                let dot_cy = h / 2;
                let b = CreateSolidBrush(rgb(114, 232, 190));
                let p = CreatePen(PS_SOLID, 1, rgb(114, 232, 190));
                let op = SelectObject(mem_dc, p);
                let ob = SelectObject(mem_dc, b);
                Ellipse(
                    mem_dc,
                    dot_cx - dot_r,
                    dot_cy - dot_r,
                    dot_cx + dot_r,
                    dot_cy + dot_r,
                );
                SelectObject(mem_dc, ob);
                SelectObject(mem_dc, op);
                DeleteObject(b);
                DeleteObject(p);

                let mut text_rc = RECT {
                    left: self.px(38),
                    top: 0,
                    right: w - self.px(16),
                    bottom: h,
                };
                SelectObject(mem_dc, self.font_main);
                SetTextColor(mem_dc, rgb(114, 232, 190));
                let wtext = wide(text);
                DrawTextW(
                    mem_dc,
                    wtext.as_ptr(),
                    (wtext.len() - 1) as i32,
                    &mut text_rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
            HudMode::Error { text } => {
                let dot_r = self.px(5);
                let dot_cx = self.px(22);
                let dot_cy = h / 2;
                let b = CreateSolidBrush(rgb(255, 188, 110));
                let p = CreatePen(PS_SOLID, 1, rgb(255, 188, 110));
                let op = SelectObject(mem_dc, p);
                let ob = SelectObject(mem_dc, b);
                Ellipse(
                    mem_dc,
                    dot_cx - dot_r,
                    dot_cy - dot_r,
                    dot_cx + dot_r,
                    dot_cy + dot_r,
                );
                SelectObject(mem_dc, ob);
                SelectObject(mem_dc, op);
                DeleteObject(b);
                DeleteObject(p);

                let mut text_rc = RECT {
                    left: self.px(38),
                    top: 0,
                    right: w - self.px(16),
                    bottom: h,
                };
                SelectObject(mem_dc, self.font_sub);
                SetTextColor(mem_dc, rgb(255, 188, 110));
                let wtext = wide(text);
                DrawTextW(
                    mem_dc,
                    wtext.as_ptr(),
                    (wtext.len() - 1) as i32,
                    &mut text_rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
            HudMode::Hidden => {}
        }

        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(mem_bmp);
        DeleteDC(mem_dc);
        EndPaint(hwnd, &ps);
    }
}

thread_local! {
    static HUD_STATE: RefCell<HudState> = RefCell::new(HudState::default());
}

unsafe extern "system" fn hud_proc(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    match message {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            HUD_STATE.with(|s| s.borrow().paint(hwnd));
            0
        }
        WM_TIMER => {
            if w == TIMER_ANIM {
                let keep = HUD_STATE.with(|cell| {
                    let mut st = cell.borrow_mut();
                    match &mut st.mode {
                        HudMode::Recording {
                            level,
                            smooth_bars,
                            tick,
                            ..
                        } => {
                            *tick = tick.wrapping_add(1);
                            let raw = (level.load(Ordering::Relaxed) as f32) / 100.0;
                            const WEIGHTS: [f32; 5] = [0.55, 0.85, 1.0, 0.82, 0.52];
                            for (i, bar) in smooth_bars.iter_mut().enumerate() {
                                let phase = ((*tick as f32) * 0.45 + (i as f32) * 1.15).sin() * 0.12;
                                let target = ((raw * WEIGHTS[i]) + if raw > 0.04 { phase } else { 0.0 })
                                    .clamp(0.05, 1.0);
                                *bar = *bar * 0.55 + target * 0.45;
                            }
                            true
                        }
                        HudMode::Transcribing { tick, .. } => {
                            *tick = tick.wrapping_add(1);
                            true
                        }
                        _ => false,
                    }
                });
                if keep {
                    InvalidateRect(hwnd, null(), 0);
                } else {
                    KillTimer(hwnd, TIMER_ANIM);
                }
                return 0;
            }
            if w == TIMER_AUTO_HIDE {
                KillTimer(hwnd, TIMER_AUTO_HIDE);
                KillTimer(hwnd, TIMER_ANIM);
                HUD_STATE.with(|s| s.borrow_mut().mode = HudMode::Hidden);
                ShowWindow(hwnd, SW_HIDE);
                return 0;
            }
            DefWindowProcW(hwnd, message, w, l)
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_ANIM);
            KillTimer(hwnd, TIMER_AUTO_HIDE);
            HUD_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if !st.font_main.is_null() {
                    DeleteObject(st.font_main);
                    st.font_main = null_mut();
                }
                if !st.font_sub.is_null() {
                    DeleteObject(st.font_sub);
                    st.font_sub = null_mut();
                }
                st.mode = HudMode::Hidden;
            });
            ACTIVE_HUD.store(0, Ordering::SeqCst);
            0
        }
        _ => DefWindowProcW(hwnd, message, w, l),
    }
}

#[derive(Default)]
pub struct VoiceHud {
    hwnd: isize,
}

impl VoiceHud {
    fn ensure_window(&mut self) -> Option<HWND> {
        if self.hwnd != 0 && unsafe { IsWindow(self.hwnd as HWND) } != 0 {
            return Some(self.hwnd as HWND);
        }
        let class = wide("FluentKey.VoiceHud");
        unsafe {
            let hinst = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(hud_proc),
                hInstance: hinst,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: class.as_ptr(),
                ..zeroed()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                wide("FluentKey Voice").as_ptr(),
                WS_POPUP,
                0,
                0,
                260,
                HUD_HEIGHT_LOGICAL,
                null_mut(),
                null_mut(),
                hinst,
                null(),
            );
            if hwnd.is_null() {
                return None;
            }
            // Request rounded corners on Windows 11 (best effort; region clipping handles Win10).
            let corner_pref: u32 = 2; // DWMWCP_ROUND
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                &corner_pref as *const u32 as *const std::ffi::c_void,
                size_of::<u32>() as u32,
            );
            HUD_STATE.with(|s| s.borrow_mut().refresh_fonts(hwnd));
            self.hwnd = hwnd as isize;
            ACTIVE_HUD.store(self.hwnd, Ordering::SeqCst);
            Some(hwnd)
        }
    }

    fn position_and_show(&mut self, hwnd: HWND) {
        unsafe {
            HUD_STATE.with(|s| s.borrow_mut().refresh_fonts(hwnd));
            let (width, height, bottom_margin) = HUD_STATE.with(|cell| {
                let st = cell.borrow();
                (
                    st.px(st.desired_width_logical()),
                    st.px(HUD_HEIGHT_LOGICAL),
                    st.px(HUD_BOTTOM_MARGIN_LOGICAL),
                )
            });
            let mut work: RECT = zeroed();
            if SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                &mut work as *mut RECT as *mut std::ffi::c_void,
                0,
            ) == 0
            {
                work = RECT {
                    left: 0,
                    top: 0,
                    right: GetSystemMetrics(SM_CXSCREEN),
                    bottom: GetSystemMetrics(SM_CYSCREEN),
                };
            }
            let x = work.left + ((work.right - work.left) - width) / 2;
            let y = work.bottom - height - bottom_margin;
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let rgn = CreateRoundRectRgn(0, 0, width + 1, height + 1, height, height);
            if !rgn.is_null() {
                SetWindowRgn(hwnd, rgn, 1);
            }
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            InvalidateRect(hwnd, null(), 0);
        }
    }

    pub fn show_recording(&mut self, level: Arc<AtomicU8>) {
        let Some(hwnd) = self.ensure_window() else {
            return;
        };
        HUD_STATE.with(|cell| {
            cell.borrow_mut().mode = HudMode::Recording {
                started: Instant::now(),
                level,
                smooth_bars: [0.12; 5],
                tick: 0,
            };
        });
        unsafe {
            KillTimer(hwnd, TIMER_AUTO_HIDE);
            SetTimer(hwnd, TIMER_ANIM, 50, None);
        }
        self.position_and_show(hwnd);
    }

    pub fn show_transcribing(&mut self) {
        let Some(hwnd) = self.ensure_window() else {
            return;
        };
        HUD_STATE.with(|cell| {
            cell.borrow_mut().mode = HudMode::Transcribing {
                started: Instant::now(),
                tick: 0,
            };
        });
        unsafe {
            KillTimer(hwnd, TIMER_AUTO_HIDE);
            SetTimer(hwnd, TIMER_ANIM, 80, None);
        }
        self.position_and_show(hwnd);
    }

    pub fn show_done(&mut self, summary: &str) {
        let Some(hwnd) = self.ensure_window() else {
            return;
        };
        HUD_STATE.with(|cell| {
            cell.borrow_mut().mode = HudMode::Done {
                text: summary.to_owned(),
            };
        });
        unsafe {
            KillTimer(hwnd, TIMER_ANIM);
            SetTimer(hwnd, TIMER_AUTO_HIDE, 1100, None);
        }
        self.position_and_show(hwnd);
    }

    pub fn show_error(&mut self, message: &str) {
        let Some(hwnd) = self.ensure_window() else {
            return;
        };
        HUD_STATE.with(|cell| {
            cell.borrow_mut().mode = HudMode::Error {
                text: message.to_owned(),
            };
        });
        unsafe {
            KillTimer(hwnd, TIMER_ANIM);
            SetTimer(hwnd, TIMER_AUTO_HIDE, 2600, None);
        }
        self.position_and_show(hwnd);
    }

    pub fn hide(&mut self) {
        if self.hwnd == 0 {
            return;
        }
        let hwnd = self.hwnd as HWND;
        unsafe {
            if IsWindow(hwnd) != 0 {
                KillTimer(hwnd, TIMER_ANIM);
                KillTimer(hwnd, TIMER_AUTO_HIDE);
                ShowWindow(hwnd, SW_HIDE);
            }
        }
        HUD_STATE.with(|cell| cell.borrow_mut().mode = HudMode::Hidden);
    }
}

pub unsafe fn close_active() {
    let hwnd = ACTIVE_HUD.load(Ordering::SeqCst) as HWND;
    if !hwnd.is_null() && IsWindow(hwnd) != 0 {
        DestroyWindow(hwnd);
    }
}
