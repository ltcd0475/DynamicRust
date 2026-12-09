// Rustamic (Dynamic Rust)
// Copyright (C) 2026 AndrewNg (AndrewQng) <https://github.com/AndrewQng/DynamicRust>
// SPDX-License-Identifier: GPL-3.0-only

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

#[cfg_attr(target_os = "linux", path = "linux/audio.rs")]
#[cfg_attr(target_os = "macos", path = "macos/audio.rs")]
mod audio;
#[cfg(target_os = "windows")]
mod backdrop;
mod browser_bridge;
#[cfg(target_os = "windows")]
mod browser_nav;
mod config;
mod i18n;
mod lyrics;
#[cfg_attr(target_os = "linux", path = "linux/media.rs")]
#[cfg_attr(target_os = "macos", path = "macos/media.rs")]
mod media;
#[cfg_attr(target_os = "linux", path = "linux/notifications.rs")]
#[cfg_attr(target_os = "macos", path = "macos/notifications.rs")]
mod notifications;
#[cfg_attr(target_os = "linux", path = "linux/perf.rs")]
#[cfg_attr(target_os = "macos", path = "macos/perf.rs")]
mod perf;
#[cfg_attr(any(target_os = "linux", target_os = "macos"), path = "linux/renderer.rs")]
mod renderer;
mod search;
mod spotify_auth;
#[cfg_attr(target_os = "linux", path = "linux/system.rs")]
#[cfg_attr(target_os = "macos", path = "macos/system.rs")]
mod system;
#[cfg_attr(target_os = "linux", path = "linux/tray.rs")]
#[cfg_attr(target_os = "macos", path = "macos/tray.rs")]
mod tray;
mod ui;

#[cfg(target_os = "windows")]
mod win_app;

#[cfg(target_os = "linux")]
#[path = "linux/app.rs"]
mod linux_app;

#[cfg(target_os = "macos")]
#[path = "macos/app.rs"]
mod macos_app;

#[cfg(target_os = "windows")]
fn main() {
    win_app::run();
}

#[cfg(target_os = "linux")]
fn main() {
    linux_app::run();
}

#[cfg(target_os = "macos")]
fn main() {
    macos_app::run();
}
