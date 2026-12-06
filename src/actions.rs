//! User-triggerable actions and their side effects.

use crate::{
    cli::Cli,
    daemon::{Snapshot, Status},
    home,
};
use anyhow::{bail, Context, Result};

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

    /// The transitional status shown while this action's command runs. Exactly the
    /// actions that change the daemon have one.
    pub fn busy_status(self) -> Option<Status> {
        match self {
            Action::Start => Some(Status::Starting),
            Action::Stop => Some(Status::Stopping),
            Action::Restart => Some(Status::Restarting),
            Action::Reload => Some(Status::Reloading),
            _ => None,
        }
    }

    pub fn dialog(self) -> Option<Dialog> {
        match self {
            Action::SetPassword => Some(Dialog::Password),
            Action::Pair => Some(Dialog::Pair),
            Action::OpenSettings => Some(Dialog::Settings),
            Action::OpenDaemonSettings => Some(Dialog::Daemon {
                enable_web_ui: false,
            }),
            Action::EnableWebUi => Some(Dialog::Daemon {
                enable_web_ui: true,
            }),
            _ => None,
        }
    }
}

/// Runs an action's side effect. Dialog and quit actions are handled by the app.
pub fn execute(action: Action, cli: &Cli, snapshot: Option<&Snapshot>) -> Result<()> {
    match action {
        Action::Start => cli.output(&["daemon", "start"]).map(drop),
        Action::Stop => cli.output(&["daemon", "stop"]).map(drop),
        Action::Restart => cli.output(&["daemon", "restart"]).map(drop),
        Action::Reload => cli.output(&["reload"]).map(drop),
        Action::OpenWebUi => open_detached(
            &snapshot
                .and_then(Snapshot::known)
                .and_then(|daemon| daemon.web_ui_url())
                .context("the daemon is not serving a WebUI")?,
        ),
        Action::OpenDaemonConfig => open_detached(&cli.home().join(home::CONFIG)),
        Action::OpenLog => open_detached(
            &snapshot
                .and_then(Snapshot::known)
                .context("the daemon's config is not available")?
                .config
                .log_path,
        ),
        Action::SetPassword
        | Action::Pair
        | Action::OpenSettings
        | Action::OpenDaemonSettings
        | Action::EnableWebUi
        | Action::Quit => {
            bail!("{action:?} is handled by the app, not executed")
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
