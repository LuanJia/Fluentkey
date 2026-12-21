//! Shared Win32 RichEdit (`Msftedit.dll` / `RICHEDIT50W`) helpers for rendering
//! Markdown translations cleanly inside native dark-mode popups.

use std::{
    ffi::CString,
    mem::zeroed,
    ptr::null,
    sync::OnceLock,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::LibraryLoader::{GetModuleHandleW, LoadLibraryW},
    UI::{
        Controls::{ShowScrollBar, EM_GETLINECOUNT, EM_GETRECT, EM_POSFROMCHAR},
        WindowsAndMessaging::*,
    },
};

const EM_SETBKGNDCOLOR: u32 = WM_USER + 67;
const EM_SETTEXTEX: u32 = WM_USER + 97;
const EM_GETSCROLLPOS: u32 = WM_USER + 221;
const ST_DEFAULT: u32 = 0;
const CP_ACP: u32 = 0;

#[repr(C)]
struct SetTextEx {
    flags: u32,
    codepage: u32,
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn load_msftedit() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| unsafe { !LoadLibraryW(wide("Msftedit.dll").as_ptr()).is_null() })
}

/// Create a read-only multiline RichEdit control (`RICHEDIT50W`) with dark background.
/// Falls back to classic `EDIT` only if `Msftedit.dll` is unavailable.
pub unsafe fn create_readonly(
    parent: HWND,
    initial_text: &str,
    extra_style: u32,
    id: usize,
    bg_colorref: u32,
    font_family: &str,
    font_pt: i32,
) -> HWND {
    let class = if load_msftedit() {
        "RICHEDIT50W"
    } else {
        "EDIT"
    };
    let hwnd = CreateWindowExW(
        0,
        wide(class).as_ptr(),
        wide("").as_ptr(),
        WS_CHILD
            | WS_VISIBLE
            | WS_VSCROLL
            | WS_TABSTOP
            | ES_MULTILINE as u32
            | ES_AUTOVSCROLL as u32
            | ES_READONLY as u32
            | ES_NOHIDESEL as u32
            | extra_style,
        0,
        0,
        1,
        1,
        parent,
        id as HMENU,
        GetModuleHandleW(null()),
        null(),
    );
    if !hwnd.is_null() && load_msftedit() {
        SendMessageW(hwnd, EM_SETBKGNDCOLOR, 0, bg_colorref as isize);
        if !initial_text.is_empty() {
            set_plain_text(hwnd, initial_text, font_family, font_pt);
        }
    } else if !hwnd.is_null() && !initial_text.is_empty() {
        SetWindowTextW(hwnd, wide(initial_text).as_ptr());
    }
    hwnd
}

/// Render Markdown content into the RichEdit control as dark-themed RTF.
pub unsafe fn set_markdown(hwnd: HWND, markdown: &str, font_family: &str, font_pt: i32) {
    if hwnd.is_null() {
        return;
    }
    if !load_msftedit() {
        let lines = markdown
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\n', "\r\n");
        SetWindowTextW(hwnd, wide(&lines).as_ptr());
        return;
    }
    let rtf = crate::markdown::markdown_to_rtf(markdown, font_family, font_pt);
    if let Ok(cstr) = CString::new(rtf) {
        let opts = SetTextEx {
            flags: ST_DEFAULT,
            codepage: CP_ACP,
        };
        SendMessageW(
            hwnd,
            EM_SETTEXTEX,
            &opts as *const SetTextEx as usize,
            cstr.as_ptr() as isize,
        );
    }
}

/// Render plain text (e.g. loading message, error, or empty string) into RichEdit.
pub unsafe fn set_plain_text(hwnd: HWND, text: &str, font_family: &str, font_pt: i32) {
    if hwnd.is_null() {
        return;
    }
    if text.is_empty() {
        SetWindowTextW(hwnd, wide("").as_ptr());
        return;
    }
    if !load_msftedit() {
        let lines = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\n', "\r\n");
        SetWindowTextW(hwnd, wide(&lines).as_ptr());
        return;
    }
    let family = if font_family.trim().is_empty() {
        crate::config::DEFAULT_POPUP_FONT_FAMILY
    } else {
        font_family.trim()
    };
    let encoded_family = crate::markdown::encode_rtf_font_name(family);
    let half_pt = (font_pt.clamp(8, 24) * 2) as u32;
    // Render as plain dark-mode RTF without Markdown parsing so error messages or
    // placeholder strings are never misinterpreted as Markdown.
    let mut rtf = String::with_capacity(text.len() + 220);
    rtf.push_str(r"{\rtf1\ansi\ansicpg65001\deff0{\fonttbl{\f0\fnil\fcharset134 ");
    rtf.push_str(&encoded_family);
    {
        use std::fmt::Write as _;
        let _ = write!(
            rtf,
            r";}}}}{{\colortbl;\red229\green236\blue242;}}\viewkind4\uc1\pard\sa60\sl276\slmult1\f0\fs{half_pt}\cf1 "
        );
    }
    for ch in text.chars() {
        match ch {
            '\\' => rtf.push_str(r"\\"),
            '{' => rtf.push_str(r"\{"),
            '}' => rtf.push_str(r"\}"),
            '\t' => rtf.push_str(r"\tab "),
            '\n' => rtf.push_str(r"\par "),
            '\r' => {}
            c if c.is_ascii() => rtf.push(c),
            c => {
                let mut utf16 = [0u16; 2];
                for unit in c.encode_utf16(&mut utf16) {
                    use std::fmt::Write as _;
                    let _ = write!(rtf, r"\u{}?", *unit as i16);
                }
            }
        }
    }
    rtf.push('}');
    if let Ok(cstr) = CString::new(rtf) {
        let opts = SetTextEx {
            flags: ST_DEFAULT,
            codepage: CP_ACP,
        };
        SendMessageW(
            hwnd,
            EM_SETTEXTEX,
            &opts as *const SetTextEx as usize,
            cstr.as_ptr() as isize,
        );
    }
}

/// Show the vertical scrollbar only when rendered content overflows the control height.
pub unsafe fn update_scrollbar(hwnd: HWND, fallback_font: HFONT) {
    if hwnd.is_null() {
        return;
    }
    ShowScrollBar(hwnd, SB_VERT, 0);
    let mut rect: RECT = zeroed();
    SendMessageW(hwnd, EM_GETRECT, 0, &mut rect as *mut _ as isize);
    let view_h = i64::from(rect.bottom - rect.top);
    if view_h <= 0 {
        return;
    }

    let dc = GetDC(hwnd);
    let mut line_h: i64 = 20;
    if !dc.is_null() {
        let old = SelectObject(dc, fallback_font);
        let mut metrics: TEXTMETRICW = zeroed();
        if GetTextMetricsW(dc, &mut metrics) != 0 && metrics.tmHeight > 0 {
            line_h = i64::from(metrics.tmHeight);
        }
        SelectObject(dc, old);
        ReleaseDC(hwnd, dc);
    }

    let len = GetWindowTextLengthW(hwnd);
    let overflow = if len <= 0 {
        false
    } else if load_msftedit() {
        let mut last_pt: POINT = zeroed();
        SendMessageW(hwnd, EM_POSFROMCHAR, &mut last_pt as *mut _ as usize, len as isize);
        let mut scroll_pt: POINT = zeroed();
        SendMessageW(hwnd, EM_GETSCROLLPOS, 0, &mut scroll_pt as *mut _ as isize);
        let content_h = i64::from(scroll_pt.y) + i64::from(last_pt.y) + line_h - i64::from(rect.top);
        let line_count = SendMessageW(hwnd, EM_GETLINECOUNT, 0, 0) as i64;
        content_h > view_h || line_count * line_h > view_h
    } else {
        let lines = SendMessageW(hwnd, EM_GETLINECOUNT, 0, 0) as i64;
        lines * line_h > view_h
    };
    ShowScrollBar(hwnd, SB_VERT, i32::from(overflow));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_ascii_font_name_does_not_leak_into_richedit_body() {
        unsafe {
            let hwnd = create_readonly(HWND_MESSAGE, "", 0, 0, 0, "微软雅黑", 12);
            assert!(!hwnd.is_null());
            set_markdown(hwnd, "嘿 **Carwan**", "微软雅黑", 12);
            let len = GetWindowTextLengthW(hwnd);
            let mut buf = vec![0u16; (len + 1) as usize];
            let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            let text = String::from_utf16_lossy(&buf[..copied.max(0) as usize]);
            DestroyWindow(hwnd);
            assert!(!text.contains("微软雅黑"), "font name leaked into body: {text:?}");
            assert_eq!(text.trim(), "嘿 Carwan");
        }
    }
}
