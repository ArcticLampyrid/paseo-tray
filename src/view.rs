//! Tray view model: a pure function of state. Menu layout and wording live in
//! `ui/tray.slint`; this decides what is shown, enabled, and which icon to use.

use crate::{
    daemon::{Daemon, Snapshot, State, Status},
    icon::Tone,
    state::{AppState, InFlight, MutationKind, TargetId},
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
    /// Running, as currently observed, and idle: commands that need a live daemon are
    /// enabled.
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
    let status = status(state);
    let daemon = state.snapshot.as_ref().and_then(Snapshot::known);
    let idle = state.idle();
    // Controls follow a current observation; what is merely shown may be the last one seen.
    let observed = state.observed();
    let seen = state.snapshot.as_ref().map(Snapshot::status);
    let live = idle && observed == Some(Status::Running);
    let error = (state.last_error.as_deref())
        .or(state.config_error())
        .or(match &state.snapshot {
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
        daemon_up: matches!(seen, Some(Status::Running | Status::Starting)),
        can_control: idle
            && matches!(
                observed,
                Some(Status::Running | Status::Starting | Status::Stopped)
            ),
        live,
        web_ui: daemon.is_some_and(|d| d.config.web_ui_enabled),
        web_ui_open: live && daemon.is_some_and(|d| d.web_ui_url().is_some()),
        daemon_known: daemon.is_some(),
        quit_stops_daemon: state.settings.auto_stop_daemon,
        tone: Tone::of(status),
        tooltip: format!("Paseo daemon: {}", status.label()),
    }
}

/// The status shown: the transition of the mutation running, or of the finished one not yet
/// observed after it, else what was last seen.
pub fn status(state: &AppState) -> Status {
    (state.activity().and_then(transition))
        .or_else(|| state.snapshot.as_ref().map(Snapshot::status))
        .unwrap_or(Status::Checking)
}

/// Config changes have none: the daemon's own status says how it is meanwhile.
fn transition(kind: MutationKind) -> Option<Status> {
    match kind {
        MutationKind::Start => Some(Status::Starting),
        MutationKind::Stop => Some(Status::Stopping),
        MutationKind::Restart => Some(Status::Restarting),
        MutationKind::Reload => Some(Status::Reloading),
        MutationKind::SavePassword | MutationKind::ApplyConfig | MutationKind::EnableRelay => None,
    }
}

/// What a dialog bound to a target shows of the mutation slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialogView {
    /// The dialog's own kind of mutation runs for its target.
    pub busy: bool,
    /// A mutation of its target may start now, so its save (or restart) is enabled.
    pub idle: bool,
}

pub fn dialog(state: &AppState, target: TargetId, kind: MutationKind) -> DialogView {
    DialogView {
        busy: state.in_flight == Some(InFlight { target, kind }),
        idle: state.accepts_mutation(target),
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
    use crate::{
        actions::Action,
        config::Settings,
        home::Config,
        state::{update, Event, Mutation},
    };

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

    fn chose(state: &AppState, action: Action) -> AppState {
        update(state, Event::Chose(action)).0
    }

    fn mutated(state: &AppState) -> AppState {
        let InFlight { target, kind } = state.in_flight.unwrap();
        let event = Event::Mutated {
            target,
            kind,
            error: None,
        };
        update(state, event).0
    }

    #[test]
    fn busy_overrides_status_and_locks_controls() {
        let state = chose(&with(running(), true), Action::Restart);
        let v = view(&state);
        assert_eq!(v.status_line, "🟡 Status: restarting…");
        assert!(!v.can_control && !v.live && !v.web_ui_open);
    }

    /// After a start the last observation still says stopped: the transition stays up and
    /// the controls stay locked until a poll shows the daemon after it.
    #[test]
    fn a_finished_command_shows_its_transition_until_observed() {
        let state = mutated(&chose(&with(State::Stopped, true), Action::Start));
        let v = view(&state);
        assert_eq!(v.status_line, "🟡 Status: starting…");
        assert!(!v.daemon_up && !v.can_control, "Start daemon, disabled");
        assert_eq!(view(&state), v);
    }

    #[test]
    fn a_config_save_keeps_the_status_and_locks_controls() {
        let mut state = with(running(), true);
        let target = state.target;
        state = update(
            &state,
            Event::Request {
                target,
                mutation: Mutation::EnableRelay,
            },
        )
        .0;
        let v = view(&state);
        assert_eq!(v.status_line, "🟢 Status: running");
        assert!(v.daemon_up && !v.can_control && !v.live);
        assert_eq!(
            dialog(&state, target, MutationKind::EnableRelay),
            DialogView {
                busy: true,
                idle: false
            }
        );
        assert_eq!(
            dialog(&state, target, MutationKind::SavePassword),
            DialogView {
                busy: false,
                idle: false
            }
        );
        let state = mutated(&state);
        assert_eq!(view(&state).status_line, "🟢 Status: running");
        assert_eq!(
            dialog(&state, target, MutationKind::EnableRelay),
            DialogView {
                busy: false,
                idle: true
            }
        );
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
