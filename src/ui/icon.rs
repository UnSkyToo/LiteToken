use std::{collections::BTreeMap, ptr::null_mut};

use windows_sys::Win32::{
    Foundation::HINSTANCE,
    UI::{HiDpi::GetSystemMetricsForDpi, WindowsAndMessaging::*},
};

// The executable, taskbar and notification area share the first icon group.
const APP_ICON_ID: usize = 1;

#[derive(Clone, Copy)]
pub(super) struct WindowIcons {
    pub small: HICON,
    pub large: HICON,
}

pub(super) struct AppIcons {
    instance: HINSTANCE,
    sizes: BTreeMap<(i32, i32), HICON>,
}

impl AppIcons {
    pub fn new(instance: HINSTANCE) -> Self {
        Self {
            instance,
            sizes: BTreeMap::new(),
        }
    }

    fn load(&mut self, width: i32, height: i32) -> HICON {
        let instance = self.instance;
        *self.sizes.entry((width, height)).or_insert_with(|| unsafe {
            let icon = LoadImageW(
                instance,
                APP_ICON_ID as *const u16,
                IMAGE_ICON,
                width,
                height,
                0,
            );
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

    pub fn for_dpi(&mut self, dpi: u32) -> WindowIcons {
        unsafe {
            WindowIcons {
                small: self.load(
                    GetSystemMetricsForDpi(SM_CXSMICON, dpi),
                    GetSystemMetricsForDpi(SM_CYSMICON, dpi),
                ),
                large: self.load(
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
