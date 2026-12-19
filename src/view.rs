//! Tray view model: a pure function of state. Menu layout and wording live in
//! `ui/tray.slint`; this decides what is shown, enabled, and which icon to use.

use crate::{
    daemon::{Daemon, Snapshot, State, Status},
    icon::Tone,
    state::AppState,
};

#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub status_line: String,
    pub address_line: String,
    pub relay_line: String,
    /// Empty when there is nothing to report.
    pub error_line: String,
    /// Daemon is running or starting, so Stop (not Start) is offered.
    pub daemon_up: bool,
    pub can_control: bool,
    /// Running and idle: commands that need a live daemon are enabled.
    pub live: bool,
    /// The WebUI feature is enabled in the daemon's config.
    pub web_ui: bool,
    /// Idle, and the running daemon serves the WebUI at a browsable address.
    pub web_ui_open: bool,
    /// The daemon's config was read, so it can be edited and its log opened.
    pub daemon_known: bool,
    pub quit_stops_daemon: bool,
    pub tone: Tone,
    pub tooltip: String,
}

pub fn view(state: &AppState) -> View {
    let status = state.status();
    let daemon = state.snapshot.as_ref().and_then(Snapshot::known);
    let idle = state.busy.is_none();
    let observed = state.observed();
    let error = state.last_error.as_ref().or(match &state.snapshot {
        Some(Snapshot::Unavailable(reason)) => Some(reason),
        _ => None,
    });

    View {
        status_line: format!("{} Status: {}", Tone::of(status).dot(), status.label()),
        address_line: daemon.map_or_else(|| "Address: unknown".into(), address_line),
        relay_line: format!(
            "Relay: {}",
            match daemon.map(Daemon::relay_enabled) {
                Some(true) => "enabled",
                Some(false) => "disabled",
                // Unavailable or not yet checked: nothing is known, least of all "off".
                None => "unknown",
            }
        ),
        error_line: error.map_or_else(String::new, |e| format!("Error: {}", summarize(e))),
        daemon_up: matches!(observed, Some(Status::Running | Status::Starting)),
        can_control: idle
            && matches!(
                observed,
                Some(Status::Running | Status::Starting | Status::Stopped)
            ),
        live: idle && observed == Some(Status::Running),
        web_ui: daemon.is_some_and(|d| d.config.web_ui_enabled),
        web_ui_open: idle && daemon.is_some_and(|d| d.web_ui_url().is_some()),
        daemon_known: daemon.is_some(),
        quit_stops_daemon: state.settings.auto_stop_daemon,
        tone: Tone::of(status),
        tooltip: format!("Paseo daemon: {}", status.label()),
    }
}

fn address_line(daemon: &Daemon) -> String {
    match &daemon.state {
        State::Running { endpoint, .. } => format!("Address: {endpoint}"),
        _ => format!("Address: {} (configured)", daemon.config.listen),
    }
}

/// First line only, capped, so a verbose CLI error cannot blow up the menu.
fn summarize(error: &str) -> String {
    const MAX: usize = 80;
    let line = error.lines().next().unwrap_or_default();
    match line.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Settings, home::Config};

    fn with(state: State, web_ui_enabled: bool) -> AppState {
        let mut app = AppState::new(
            Settings::default(),
            Some(crate::autostart::LaunchAtLogin::Off),
        );
        app.snapshot = Some(Snapshot::Known(Daemon {
            config: Config {
                listen: "0.0.0.0:6767".into(),
                relay_enabled: false,
                web_ui_enabled,
                log_path: "/tmp/daemon.log".into(),
            },
            state,
        }));
        app
    }

    fn running() -> State {
        State::Running {
            endpoint: crate::rpc::Endpoint::parse("127.0.0.1:6767").unwrap(),
            relay_enabled: true,
        }
    }

    #[test]
    fn running_view_shows_status_address_relay_and_webui() {
        let v = view(&with(running(), true));
        assert_eq!(v.status_line, "🟢 Status: running");
        assert_eq!(v.address_line, "Address: 127.0.0.1:6767");
        assert_eq!(v.relay_line, "Relay: enabled");
        assert!(
            v.daemon_up && v.live && v.can_control && v.web_ui && v.web_ui_open && v.daemon_known
        );
        assert_eq!(v.tone, Tone::Ok);
    }

    #[test]
    fn webui_hidden_when_feature_disabled() {
        assert!(!view(&with(running(), false)).web_ui);
    }

    #[test]
    fn webui_on_a_unix_socket_is_shown_but_cannot_be_opened() {
        let unix = State::Running {
            endpoint: crate::rpc::Endpoint::Unix("/run/paseo.sock".into()),
            relay_enabled: false,
        };
        let v = view(&with(unix, true));
        assert!(v.web_ui && v.live && !v.web_ui_open);
        assert_eq!(v.address_line, "Address: unix:///run/paseo.sock");
    }

    #[test]
    fn stopped_view_offers_start_and_disables_live_commands() {
        let v = view(&with(State::Stopped, true));
        assert!(!v.daemon_up && !v.live && v.can_control);
        assert_eq!(v.address_line, "Address: 0.0.0.0:6767 (configured)");
        assert_eq!(v.relay_line, "Relay: disabled", "the configured relay");
        assert_eq!(v.tone, Tone::Idle);
    }

    #[test]
    fn busy_overrides_status_and_locks_controls() {
        let mut state = with(running(), true);
        state.busy = Some(Status::Restarting);
        let v = view(&state);
        assert_eq!(v.status_line, "🟡 Status: restarting…");
        assert!(!v.can_control && !v.live);
    }

    #[test]
    fn unavailable_shows_the_reason_and_locks_daemon_items() {
        let mut state = AppState::new(
            Settings::default(),
            Some(crate::autostart::LaunchAtLogin::Off),
        );
        state.snapshot = Some(Snapshot::Unavailable("invalid config\nmore".into()));
        let v = view(&state);
        assert_eq!(v.error_line, "Error: invalid config");
        assert_eq!(v.address_line, "Address: unknown");
        assert_eq!(v.relay_line, "Relay: unknown", "not disabled");
        assert!(!v.daemon_known && !v.can_control);
        assert_eq!(v.tone, Tone::Error);
        assert_eq!(v, view(&state), "same state, same view: nothing to redraw");
    }

    #[test]
    fn before_the_first_poll_the_relay_is_unknown() {
        let state = AppState::new(
            Settings::default(),
            Some(crate::autostart::LaunchAtLogin::Off),
        );
        assert_eq!(view(&state).relay_line, "Relay: unknown");
    }

    /// The advice must survive the cut, however long the address.
    #[test]
    fn a_refused_connection_shows_what_to_do() {
        use crate::rpc::{mock, Connection, Endpoint, Route};
        let daemon = mock::spawn(mock::Behaviour {
            reject: Some("password_required"),
            ..mock::Behaviour::daemon()
        });
        let endpoint = Endpoint::parse(&daemon.listen).unwrap();
        let error = Connection::open(Route::Legacy(&endpoint, None))
            .err()
            .unwrap();
        let mut state = AppState::new(
            Settings::default(),
            Some(crate::autostart::LaunchAtLogin::Off),
        );
        // As `Observer::observe` reports it.
        state.snapshot = Some(Snapshot::Unavailable(format!("{error:#}")));
        let line = view(&state).error_line;
        assert!(
            line.starts_with(
                "Error: Password required; stop and start the daemon with Paseo 0.22.0+"
            ),
            "{line}"
        );
    }

    #[test]
    fn summarize_truncates_on_char_boundaries() {
        assert_eq!(summarize(&"错".repeat(200)).chars().count(), 81);
    }
}
