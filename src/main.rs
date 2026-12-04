#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
use litetoken::{app, domain, pricing};

#[cfg(windows)]
mod ui;

#[cfg(windows)]
fn main() {
    if let Err(error) = ui::run() {
        ui::report_error(&error);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("LiteToken requires Windows.");
}
