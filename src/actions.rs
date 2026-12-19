//! What the menu asks for, and the side effects that need no reducer bookkeeping.
//!
//! A menu item is an `Action`; `Action::intent` says what it means. Daemon commands are
//! `LifecycleCommand`s, which `state::update` runs as mutations; opening something with the
//! system handler is an `External`, which changes nothing and runs here.

use crate::{cli::Cli, daemon::Snapshot, home};
use anyhow::{Context, Result};

/// A menu item. Its id is the variant name (`id`/`from_id`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Start,
    Stop,
    Restart,
    Reload,
    SetPassword,
    Pair,
    OpenSettings,
    OpenDaemonSettings,
    EnableWebUi,
    OpenWebUi,
    OpenDaemonConfig,
    OpenLog,
    Quit,
}

/// What choosing an `Action` means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Open(Dialog),
    Command(LifecycleCommand),
    OpenExternal(External),
    Quit,
}

/// Windows the tray can open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialog {
    Password,
    Pair,
    /// The tray's own settings.
    Settings,
    /// The daemon's address, relay and WebUI. Opens with the WebUI box ticked when asked to.
    Daemon {
        enable_web_ui: bool,
    },
}

/// A `paseo` command that changes the daemon's lifecycle or makes it reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleCommand {
    Start,
    Stop,
    Restart,
    Reload,
}

/// Something opened with the system handler. Read-only: it changes nothing in the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum External {
    WebUi,
    DaemonConfig,
    Log,
}

impl Action {
    const ALL: [Action; 13] = [
        Action::Start,
        Action::Stop,
        Action::Restart,
        Action::Reload,
        Action::SetPassword,
        Action::Pair,
        Action::OpenSettings,
        Action::OpenDaemonSettings,
        Action::EnableWebUi,
        Action::OpenWebUi,
        Action::OpenDaemonConfig,
        Action::OpenLog,
        Action::Quit,
    ];

    /// Stable menu-item id (the Slint tray sends these); the inverse of `from_id`.
    pub fn id(self) -> String {
        format!("{self:?}")
    }

    pub fn from_id(id: &str) -> Option<Action> {
        Self::ALL.into_iter().find(|a| a.id() == id)
    }

    pub fn intent(self) -> Intent {
        match self {
            Action::Start => Intent::Command(LifecycleCommand::Start),
            Action::Stop => Intent::Command(LifecycleCommand::Stop),
            Action::Restart => Intent::Command(LifecycleCommand::Restart),
            Action::Reload => Intent::Command(LifecycleCommand::Reload),
            Action::SetPassword => Intent::Open(Dialog::Password),
            Action::Pair => Intent::Open(Dialog::Pair),
            Action::OpenSettings => Intent::Open(Dialog::Settings),
            Action::OpenDaemonSettings => Intent::Open(Dialog::Daemon {
                enable_web_ui: false,
            }),
            Action::EnableWebUi => Intent::Open(Dialog::Daemon {
                enable_web_ui: true,
            }),
            Action::OpenWebUi => Intent::OpenExternal(External::WebUi),
            Action::OpenDaemonConfig => Intent::OpenExternal(External::DaemonConfig),
            Action::OpenLog => Intent::OpenExternal(External::Log),
            Action::Quit => Intent::Quit,
        }
    }
}

impl LifecycleCommand {
    /// Runs the command to completion. Success means paseo exited cleanly, not that the
    /// daemon is in any particular state: only an observation says that.
    pub fn run(self, cli: &Cli) -> Result<()> {
        let args: &[&str] = match self {
            LifecycleCommand::Start => &["daemon", "start"],
            LifecycleCommand::Stop => &["daemon", "stop"],
            LifecycleCommand::Restart => &["daemon", "restart"],
            LifecycleCommand::Reload => &["reload"],
        };
        cli.output(args).map(drop)
    }
}

impl External {
    pub fn open(self, cli: &Cli, snapshot: Option<&Snapshot>) -> Result<()> {
        let daemon = snapshot.and_then(Snapshot::known);
        match self {
            External::WebUi => open_detached(
                &daemon
                    .and_then(|daemon| daemon.web_ui_url())
                    .context("the daemon is not serving a WebUI")?,
            ),
            External::DaemonConfig => open_detached(&cli.home().join(home::CONFIG)),
            External::Log => open_detached(
                &daemon
                    .context("the daemon's config is not available")?
                    .config
                    .log_path,
            ),
        }
    }
}

fn open_detached(target: &(impl AsRef<std::ffi::OsStr> + ?Sized)) -> Result<()> {
    open::that_detached(target).context("opening with the system handler")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip() {
        for action in Action::ALL {
            assert_eq!(Action::from_id(&action.id()), Some(action));
        }
    }
}
