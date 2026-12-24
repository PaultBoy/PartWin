use windows_sys::Win32::Foundation::{COLORREF, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush,
    DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC,
    DeleteObject, DrawTextW, FW_BOLD, FW_NORMAL, FillRect, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN,
    PS_SOLID, RoundRect, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};

pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
}

pub const BG: COLORREF = rgb(20, 22, 26);
pub const PANEL: COLORREF = rgb(26, 30, 36);
pub const PANEL_BORDER: COLORREF = rgb(38, 44, 53);
pub const FIELD_BG: COLORREF = rgb(21, 25, 31);
pub const TEXT: COLORREF = rgb(232, 234, 237);
pub const MUTED: COLORREF = rgb(154, 163, 173);
pub const FAINT: COLORREF = rgb(127, 136, 148);
pub const PRIMARY_BG: COLORREF = rgb(43, 63, 158);
pub const PRIMARY_BORDER: COLORREF = rgb(51, 80, 196);
pub const PRIMARY_HOVER: COLORREF = rgb(53, 76, 184);
pub const DANGER_BG: COLORREF = rgb(58, 31, 31);
pub const DANGER_BORDER: COLORREF = rgb(125, 58, 58);
pub const DANGER_HOVER: COLORREF = rgb(74, 38, 38);
pub const BUTTON_BG: COLORREF = rgb(29, 33, 39);
pub const BUTTON_BORDER: COLORREF = rgb(47, 55, 66);
pub const BUTTON_HOVER: COLORREF = rgb(35, 41, 51);
pub const NOTICE_BG: COLORREF = rgb(42, 33, 21);
pub const NOTICE_BORDER: COLORREF = rgb(125, 90, 42);
pub const NOTICE_TEXT: COLORREF = rgb(255, 217, 160);
pub const ERROR_BG: COLORREF = rgb(42, 26, 26);
pub const ERROR_BORDER: COLORREF = rgb(125, 58, 58);
pub const ERROR_TEXT: COLORREF = rgb(255, 180, 180);
pub const INFO_BG: COLORREF = rgb(23, 34, 51);
pub const INFO_BORDER: COLORREF = rgb(47, 70, 104);
pub const INFO_TEXT: COLORREF = rgb(207, 224, 255);
pub const FREE_BG: COLORREF = rgb(18, 21, 26);
pub const FREE_BORDER: COLORREF = rgb(32, 38, 46);

pub const ROLE_DATA_BG: COLORREF = rgb(34, 49, 63);
pub const ROLE_DATA_BORDER: COLORREF = rgb(58, 74, 92);
pub const ROLE_EFI_BG: COLORREF = rgb(43, 76, 134);
pub const ROLE_EFI_BORDER: COLORREF = rgb(63, 111, 196);
pub const ROLE_MSR_BG: COLORREF = rgb(52, 59, 68);
pub const ROLE_MSR_BORDER: COLORREF = rgb(74, 82, 93);
pub const ROLE_RECOVERY_BG: COLORREF = rgb(93, 69, 34);
pub const ROLE_RECOVERY_BORDER: COLORREF = rgb(138, 106, 53);
pub const ROLE_BOOT_BG: COLORREF = rgb(64, 51, 110);
pub const ROLE_BOOT_BORDER: COLORREF = rgb(111, 91, 184);
pub const ROLE_LINUX_BG: COLORREF = rgb(44, 91, 69);
pub const ROLE_LINUX_BORDER: COLORREF = rgb(63, 125, 95);
pub const ROLE_HIDDEN_BG: COLORREF = rgb(48, 54, 62);
pub const ROLE_HIDDEN_BORDER: COLORREF = rgb(86, 95, 107);
pub const ROLE_EXTENDED_BG: COLORREF = rgb(23, 27, 33);
pub const ROLE_EXTENDED_BORDER: COLORREF = rgb(74, 85, 99);

pub struct Fonts {
    pub title: HFONT,
    pub heading: HFONT,
    pub body: HFONT,
    pub small: HFONT,
    pub bold: HFONT,
}

impl Fonts {
    pub fn new() -> Self {
        Self {
            title: create_font(27, FW_BOLD),
            heading: create_font(17, 600),
            body: create_font(15, FW_NORMAL),
            small: create_font(12, FW_NORMAL),
            bold: create_font(14, 600),
        }
    }

    pub fn destroy(&self) {
        for font in [self.title, self.heading, self.body, self.small, self.bold] {
            if !font.is_null() {
                unsafe {
                    DeleteObject(font as HGDIOBJ);
                }
            }
        }
    }
}

pub fn create_font(height: i32, weight: u32) -> HFONT {
    let face: Vec<u16> = "Segoe UI"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            0,
            0,
            0,
            5,
            0,
            face.as_ptr(),
        )
    }
}

pub fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn fill_rect(hdc: HDC, rect: &RECT, color: COLORREF) {
    let brush: HBRUSH = unsafe { CreateSolidBrush(color) };
    if !brush.is_null() {
        unsafe {
            FillRect(hdc, rect, brush);
            DeleteObject(brush as HGDIOBJ);
        }
    }
}

pub fn frame_rect(hdc: HDC, rect: &RECT, color: COLORREF) {
    let brush: HBRUSH = unsafe { CreateSolidBrush(color) };
    if !brush.is_null() {
        unsafe {
            windows_sys::Win32::Graphics::Gdi::FrameRect(hdc, rect, brush);
            DeleteObject(brush as HGDIOBJ);
        }
    }
}

pub fn round_rect(hdc: HDC, rect: &RECT, radius: i32, fill: COLORREF, border: COLORREF) {
    let brush: HBRUSH = unsafe { CreateSolidBrush(fill) };
    let pen: HPEN = unsafe { CreatePen(PS_SOLID, 1, border) };
    if brush.is_null() || pen.is_null() {
        if !brush.is_null() {
            unsafe {
                DeleteObject(brush as HGDIOBJ);
            }
        }
        if !pen.is_null() {
            unsafe {
                DeleteObject(pen as HGDIOBJ);
            }
        }
        return;
    }
    unsafe {
        let old_brush = SelectObject(hdc, brush as HGDIOBJ);
        let old_pen = SelectObject(hdc, pen as HGDIOBJ);
        RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        );
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(brush as HGDIOBJ);
        DeleteObject(pen as HGDIOBJ);
    }
}

pub fn draw_text_line(hdc: HDC, font: HFONT, rect: &RECT, text: &str, color: COLORREF, flags: u32) {
    let wide = to_wide(text);
    let mut rect_copy = *rect;
    unsafe {
        let old_font = SelectObject(hdc, font as HGDIOBJ);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, color);
        DrawTextW(hdc, wide.as_ptr(), -1, &mut rect_copy, flags | DT_NOPREFIX);
        SelectObject(hdc, old_font);
    }
}

pub fn text_left_color(_rect: &RECT) -> u32 {
    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS
}

pub fn text_center(_rect: &RECT) -> u32 {
    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Normal,
    Primary,
    Danger,
}

#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    hdc: HDC,
    fonts: &Fonts,
    rect: RECT,
    text: &str,
    kind: ButtonKind,
    enabled: bool,
    hovered: bool,
) {
    let (fill, border, text_color) = if !enabled {
        (rgb(26, 30, 36), rgb(42, 48, 57), rgb(110, 118, 128))
    } else {
        match kind {
            ButtonKind::Primary => (
                if hovered { PRIMARY_HOVER } else { PRIMARY_BG },
                PRIMARY_BORDER,
                TEXT,
            ),
            ButtonKind::Danger => (
                if hovered { DANGER_HOVER } else { DANGER_BG },
                DANGER_BORDER,
                TEXT,
            ),
            ButtonKind::Normal => (
                if hovered { BUTTON_HOVER } else { BUTTON_BG },
                BUTTON_BORDER,
                TEXT,
            ),
        }
    };
    round_rect(hdc, &rect, 12, fill, border);
    draw_text_line(hdc, fonts.body, &rect, text, text_color, text_center(&rect));
}

pub fn make_buffer(hdc: HDC, width: i32, height: i32) -> (HDC, HGDIOBJ) {
    unsafe {
        let mem = CreateCompatibleDC(hdc);
        let bitmap = CreateCompatibleBitmap(hdc, width.max(1), height.max(1));
        let old = SelectObject(mem, bitmap as HGDIOBJ);
        (mem, old)
    }
}

pub fn free_buffer(mem: HDC, old: HGDIOBJ) {
    unsafe {
        let bitmap = SelectObject(mem, old);
        if !bitmap.is_null() {
            DeleteObject(bitmap as HGDIOBJ);
        }
        DeleteDC(mem);
    }
}
