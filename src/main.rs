// Release builds are GUI programs on Windows, so no console window opens beside the tray;
// debug builds keep one for diagnostics.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod app;
mod autostart;
mod cli;
mod config;
mod daemon;
mod daemon_config;
mod dialogs;
mod fsutil;
mod home;
mod icon;
mod pairing;
mod password;
#[cfg(windows)]
mod pipe;
mod rpc;
#[cfg(windows)]
mod session;
mod state;
mod view;
mod watch;

slint::include_modules!();

fn main() -> anyhow::Result<()> {
    app::run()
}
