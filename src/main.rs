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
mod rpc;
mod state;
mod view;
mod watch;

slint::include_modules!();

fn main() -> anyhow::Result<()> {
    app::run()
}
