#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
use litetoken::{app, domain, pricing};

#[cfg(windows)]
mod ui;

#[cfg(windows)]
fn main() {
    if let Err(error) = app::Backend::open().and_then(ui::run) {
        use std::ptr::null_mut;
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

        let message: Vec<u16> = error.encode_utf16().chain(Some(0)).collect();
        let title: Vec<u16> = "LiteToken".encode_utf16().chain(Some(0)).collect();
        // Both nul-terminated strings are alive for the duration of the call.
        unsafe {
            MessageBoxW(
                null_mut(),
                message.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            )
        };
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("LiteToken requires Windows.");
}
