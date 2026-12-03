use std::ptr::null_mut;

use windows_sys::Win32::{
    Foundation::RECT,
    Graphics::Gdi::*,
    UI::WindowsAndMessaging::{DI_NORMAL, DrawIconEx, HICON},
};

pub type Color = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Box2 {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Box2 {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    pub fn inset(self, d: i32) -> Self {
        Self::new(self.x + d, self.y + d, self.w - d * 2, self.h - d * 2)
    }

    pub fn pixels(self, dpi: u32, scroll: i32) -> RECT {
        RECT {
            left: scale(self.x, dpi),
            top: scale(self.y - scroll, dpi),
            right: scale(self.x + self.w, dpi),
            bottom: scale(self.y + self.h - scroll, dpi),
        }
    }
}

pub struct Theme {
    pub high_contrast: bool,
    pub bg: Color,
    pub surface: Color,
    pub text: Color,
    pub muted: Color,
    pub line: Color,
    pub grid: Color,
    pub subdued: Color,
    pub selection: Color,
    pub accent: Color,
    pub accent_dark: Color,
    pub primary: Color,
    pub primary_hover: Color,
    pub on_primary: Color,
    pub danger: Color,
    pub bar: Color,
    pub heat: [Color; 5],
    pub heat_text: [Color; 5],
}

pub const fn rgb(hex: u32) -> Color {
    ((hex >> 16) & 255) | (hex & 0xFF00) | ((hex & 255) << 16)
}

pub fn blend(background: Color, foreground: Color, opacity: u8) -> Color {
    if opacity == 255 {
        return foreground;
    }
    let weight = u32::from(opacity);
    let channel = |shift: u32| -> Color {
        let bg = (background >> shift) & 255_u32;
        let fg = (foreground >> shift) & 255_u32;
        ((bg * (255 - weight) + fg * weight + 127_u32) / 255_u32) << shift
    };
    channel(0) | channel(8) | channel(16)
}

impl Theme {
    pub fn new(dark: bool, high_contrast: bool) -> Self {
        if high_contrast {
            let bg = unsafe { GetSysColor(COLOR_WINDOW) };
            let text = unsafe { GetSysColor(COLOR_WINDOWTEXT) };
            let selection = unsafe { GetSysColor(COLOR_HIGHLIGHT) };
            let on_primary = unsafe { GetSysColor(COLOR_HIGHLIGHTTEXT) };
            return Self {
                high_contrast: true,
                bg,
                surface: bg,
                text,
                muted: text,
                line: text,
                grid: text,
                subdued: bg,
                selection: bg,
                accent: selection,
                accent_dark: text,
                primary: selection,
                primary_hover: selection,
                on_primary,
                danger: text,
                bar: selection,
                heat: [bg, selection, selection, selection, selection],
                heat_text: [text, on_primary, on_primary, on_primary, on_primary],
            };
        }
        if dark {
            Self {
                high_contrast: false,
                bg: rgb(0x151F22),
                surface: rgb(0x1E2A2E),
                text: rgb(0xEDF5F5),
                muted: rgb(0xB7C9CC),
                line: rgb(0x3B5156),
                grid: rgb(0x314448),
                subdued: rgb(0x28383C),
                selection: rgb(0x2B535B),
                accent: rgb(0x9AE4E8),
                accent_dark: rgb(0x9AE4E8),
                primary: rgb(0x9AE4E8),
                primary_hover: rgb(0xB9F1F3),
                on_primary: rgb(0x102228),
                danger: rgb(0xFFB7BC),
                bar: rgb(0x4DB8C3),
                heat: [0x28383C, 0x29474E, 0x355A62, 0x42717A, 0x87D8DF].map(rgb),
                heat_text: [0xEDF5F5, 0xEDF5F5, 0xEDF5F5, 0xEDF5F5, 0x102228].map(rgb),
            }
        } else {
            Self {
                high_contrast: false,
                bg: rgb(0xF1F5F6),
                surface: rgb(0xFFFFFF),
                text: rgb(0x202B30),
                muted: rgb(0x4A5C63),
                line: rgb(0xCCD9DC),
                grid: rgb(0xDCE6E8),
                subdued: rgb(0xE9EFF0),
                selection: rgb(0xC9E8EB),
                accent: rgb(0x07545E),
                accent_dark: rgb(0x07545E),
                primary: rgb(0x0B6B76),
                primary_hover: rgb(0x07545E),
                on_primary: rgb(0xFFFFFF),
                danger: rgb(0x9E3740),
                bar: rgb(0x14818B),
                heat: [0xE9EFF0, 0xD5EEF0, 0xA6D9DE, 0x75BBC4, 0x0B6B76].map(rgb),
                heat_text: [0x202B30, 0x202B30, 0x202B30, 0x202B30, 0xFFFFFF].map(rgb),
            }
        }
    }
}

pub fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

pub fn scale(value: i32, dpi: u32) -> i32 {
    (value as i64 * dpi as i64 / 96) as i32
}

pub fn unscale(value: i32, dpi: u32) -> i32 {
    (value as i64 * 96 / dpi.max(96) as i64) as i32
}

pub struct Canvas {
    pub dc: HDC,
    dest: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    saved: i32,
    dirty: RECT,
    area: RECT,
    dpi: u32,
    scroll: i32,
    fonts: Vec<(i32, bool, HFONT)>,
}

impl Canvas {
    pub fn new(dest: HDC, dirty: RECT, dpi: u32, scroll: i32) -> Self {
        unsafe {
            let width = dirty.right - dirty.left;
            let height = dirty.bottom - dirty.top;
            let mut dc = CreateCompatibleDC(dest);
            let bitmap = if dc.is_null() {
                null_mut()
            } else {
                CreateCompatibleBitmap(dest, width, height)
            };
            let old_bitmap = if bitmap.is_null() {
                if !dc.is_null() {
                    DeleteDC(dc);
                }
                dc = dest;
                null_mut()
            } else {
                SelectObject(dc, bitmap)
            };
            let saved = SaveDC(dc);
            SetBkMode(dc, TRANSPARENT as i32);
            Self {
                dc,
                dest,
                bitmap,
                old_bitmap,
                saved,
                dirty,
                area: if bitmap.is_null() {
                    dirty
                } else {
                    RECT {
                        left: 0,
                        top: 0,
                        right: width,
                        bottom: height,
                    }
                },
                dpi,
                scroll,
                fonts: Vec::with_capacity(8),
            }
        }
    }

    pub fn rect(&self, b: Box2) -> RECT {
        let mut rect = b.pixels(self.dpi, self.scroll);
        if !self.bitmap.is_null() {
            rect.left -= self.dirty.left;
            rect.right -= self.dirty.left;
            rect.top -= self.dirty.top;
            rect.bottom -= self.dirty.top;
        }
        rect
    }

    fn visible(&self, r: RECT) -> bool {
        r.right > self.area.left
            && r.left < self.area.right
            && r.bottom > self.area.top
            && r.top < self.area.bottom
    }

    pub fn fill_view(&self, color: Color) {
        self.fill_rect(self.area, color);
    }

    fn fill_rect(&self, r: RECT, color: Color) {
        if self.visible(r) {
            unsafe {
                let brush = CreateSolidBrush(color);
                FillRect(self.dc, &r, brush);
                DeleteObject(brush);
            }
        }
    }

    pub fn fill(&self, b: Box2, color: Color) {
        self.fill_rect(self.rect(b), color);
    }

    pub fn icon(&self, bounds: Box2, icon: HICON) {
        let r = self.rect(bounds);
        if !icon.is_null() && self.visible(r) {
            unsafe { DrawIconEx(self.dc, r.left, r.top, icon, 0, 0, 0, null_mut(), DI_NORMAL) };
        }
    }

    pub fn rounded(&self, b: Box2, radius: i32, color: Color, border: Option<Color>) {
        let r = self.rect(b);
        if !self.visible(r) || b.w < 1 || b.h < 1 {
            return;
        }
        let diameter = scale(radius * 2, self.dpi);
        unsafe {
            let brush = CreateSolidBrush(color);
            let pen = border.map(|color| CreatePen(PS_SOLID, 1, color));
            let old_brush = SelectObject(self.dc, brush);
            let old_pen = SelectObject(self.dc, pen.unwrap_or_else(|| GetStockObject(NULL_PEN)));
            RoundRect(
                self.dc, r.left, r.top, r.right, r.bottom, diameter, diameter,
            );
            SelectObject(self.dc, old_pen);
            SelectObject(self.dc, old_brush);
            DeleteObject(brush);
            if let Some(pen) = pen {
                DeleteObject(pen);
            }
        }
    }

    pub fn focus(&self, b: Box2, color: Color) {
        self.fill(Box2::new(b.x, b.y, b.w, 1), color);
        self.fill(Box2::new(b.x, b.y + b.h - 1, b.w, 1), color);
        self.fill(Box2::new(b.x, b.y, 1, b.h), color);
        self.fill(Box2::new(b.x + b.w - 1, b.y, 1, b.h), color);
    }

    fn select_font(&mut self, size: i32, bold: bool) {
        unsafe {
            let font = if let Some((_, _, handle)) =
                self.fonts.iter().find(|row| row.0 == size && row.1 == bold)
            {
                *handle
            } else {
                let face = wide("Segoe UI");
                let font = CreateFontW(
                    -scale(size, self.dpi),
                    0,
                    0,
                    0,
                    if bold { 600 } else { 400 },
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET as u32,
                    OUT_DEFAULT_PRECIS as u32,
                    CLIP_DEFAULT_PRECIS as u32,
                    CLEARTYPE_QUALITY as u32,
                    DEFAULT_PITCH as u32,
                    face.as_ptr(),
                );
                self.fonts.push((size, bold, font));
                font
            };
            if !font.is_null() {
                SelectObject(self.dc, font);
            }
        }
    }

    pub(super) fn text_width(&mut self, value: &str, size: i32, bold: bool) -> i32 {
        self.select_font(size, bold);
        let mut bounds = RECT::default();
        unsafe {
            DrawTextW(
                self.dc,
                wide(value).as_ptr(),
                -1,
                &mut bounds,
                DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
        unscale(bounds.right, self.dpi) + 1
    }

    pub fn text(&mut self, b: Box2, value: &str, size: i32, bold: bool, color: Color, flags: u32) {
        let mut r = self.rect(b);
        if !self.visible(r) || b.w < 1 || b.h < 1 {
            return;
        }
        self.select_font(size, bold);
        unsafe {
            SetTextColor(self.dc, color);
            DrawTextW(
                self.dc,
                wide(value).as_ptr(),
                -1,
                &mut r,
                DT_NOPREFIX | flags,
            );
        }
    }

    pub fn left(&mut self, b: Box2, value: &str, size: i32, bold: bool, color: Color) {
        self.text(
            b,
            value,
            size,
            bold,
            color,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
    }

    pub fn center(&mut self, b: Box2, value: &str, size: i32, bold: bool, color: Color) {
        self.text(
            b,
            value,
            size,
            bold,
            color,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
    }

    pub fn right(&mut self, b: Box2, value: &str, size: i32, bold: bool, color: Color) {
        self.text(
            b,
            value,
            size,
            bold,
            color,
            DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            if self.saved != 0 {
                RestoreDC(self.dc, self.saved);
            } else {
                SelectObject(self.dc, GetStockObject(DEFAULT_GUI_FONT));
            }
            for (_, _, font) in &self.fonts {
                DeleteObject(*font);
            }
            if !self.bitmap.is_null() {
                BitBlt(
                    self.dest,
                    self.dirty.left,
                    self.dirty.top,
                    self.dirty.right - self.dirty.left,
                    self.dirty.bottom - self.dirty.top,
                    self.dc,
                    0,
                    0,
                    SRCCOPY,
                );
                SelectObject(self.dc, self.old_bitmap);
                DeleteObject(self.bitmap);
                DeleteDC(self.dc);
            }
        }
    }
}
