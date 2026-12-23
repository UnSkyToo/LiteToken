use std::{collections::BTreeMap, ptr::null_mut};

use windows_sys::Win32::{
    Foundation::HINSTANCE,
    UI::{HiDpi::GetSystemMetricsForDpi, WindowsAndMessaging::*},
};

// Keep the original notification icon separate from the main window mark.
const TRAY_ICON_ID: usize = 1;
const WINDOW_ICON_ID: usize = 2;

#[derive(Clone, Copy)]
pub(super) struct WindowIcons {
    pub small: HICON,
    pub large: HICON,
}

pub(super) struct AppIcons {
    instance: HINSTANCE,
    sizes: BTreeMap<(usize, i32, i32), HICON>,
}

impl AppIcons {
    pub fn new(instance: HINSTANCE) -> Self {
        Self {
            instance,
            sizes: BTreeMap::new(),
        }
    }

    fn load(&mut self, id: usize, width: i32, height: i32) -> HICON {
        let instance = self.instance;
        *self
            .sizes
            .entry((id, width, height))
            .or_insert_with(|| unsafe {
                let icon = LoadImageW(instance, id as *const u16, IMAGE_ICON, width, height, 0);
                if icon.is_null() {
                    CopyImage(
                        LoadIconW(null_mut(), IDI_APPLICATION),
                        IMAGE_ICON,
                        width,
                        height,
                        0,
                    )
                } else {
                    icon
                }
            })
    }

    pub fn tray(&mut self, dpi: u32) -> WindowIcons {
        self.pair(TRAY_ICON_ID, dpi)
    }

    pub fn window(&mut self, dpi: u32) -> WindowIcons {
        self.pair(WINDOW_ICON_ID, dpi)
    }

    fn pair(&mut self, id: usize, dpi: u32) -> WindowIcons {
        unsafe {
            WindowIcons {
                small: self.load(
                    id,
                    GetSystemMetricsForDpi(SM_CXSMICON, dpi),
                    GetSystemMetricsForDpi(SM_CYSMICON, dpi),
                ),
                large: self.load(
                    id,
                    GetSystemMetricsForDpi(SM_CXICON, dpi),
                    GetSystemMetricsForDpi(SM_CYICON, dpi),
                ),
            }
        }
    }
}

impl Drop for AppIcons {
    fn drop(&mut self) {
        for &icon in self.sizes.values() {
            if !icon.is_null() {
                unsafe { DestroyIcon(icon) };
            }
        }
    }
}
