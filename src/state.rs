//! Application state and its pure transition function.
//! `update` performs no I/O: it returns `Effect`s for the event loop to run.

use crate::{
    actions::{Action, Dialog},
    autostart::LaunchAtLogin,
    config::Settings,
    daemon::{Daemon, Snapshot, State, Status},
};

#[derive(Debug, Clone, PartialEq)]
pub struct AppState {
    pub settings: Settings,
    /// `None` until the first poll completes.
    pub snapshot: Option<Snapshot>,
    /// Transitional status while a daemon command is running.
    pub busy: Option<Status>,
    /// What the OS has registered, as last read back; `None` while no readback has
    /// succeeded.
    pub launch_at_login: Option<LaunchAtLogin>,
    launch_sync: LaunchSync,
    pub last_error: Option<String>,
    /// Bumped whenever the CLI path or daemon home changes; polls from an older
    /// generation describe a different daemon and are dropped.
    pub generation: u64,
    bootstrapped: bool,
    quit: Quit,
}

/// Registering launch at login. One worker at a time, since two would race on the same
/// task and `Run` value; of the modes saved meanwhile, only the latest waits its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum LaunchSync {
    #[default]
    Idle,
    Applying {
        target: LaunchAtLogin,
        queued: Option<LaunchAtLogin>,
    },
}

/// How far quitting has got. The tray exits once the daemon is dealt with and no
/// launch-at-login worker is running: one cut off halfway could leave both registrations,
/// or none, and a queued mode would never be registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Quit {
    #[default]
    No,
    /// Waiting for a daemon command: the one running, or the stop.
    Daemon,
    /// The daemon is dealt with; waiting for launch at login to be registered.
    Registration,
}

impl AppState {
    pub fn new(settings: Settings, launch_at_login: Option<LaunchAtLogin>) -> Self {
        Self {
            settings,
            snapshot: None,
            busy: None,
            launch_at_login,
            launch_sync: LaunchSync::Idle,
            last_error: None,
            generation: 0,
            bootstrapped: false,
            quit: Quit::No,
        }
    }

    /// Status for display: a running command overrides what was last observed.
    pub fn status(&self) -> Status {
        self.busy
            .or_else(|| self.observed())
            .unwrap_or(Status::Checking)
    }

    pub fn observed(&self) -> Option<Status> {
        self.snapshot.as_ref().map(Snapshot::status)
    }

    /// The launch-at-login mode most recently asked for, for the settings dialog.
    pub fn desired_launch_at_login(&self) -> LaunchAtLogin {
        match self.launch_sync {
            LaunchSync::Applying {
                queued: Some(mode), ..
            }
            | LaunchSync::Applying { target: mode, .. } => mode,
            LaunchSync::Idle => self.launch_at_login.unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Polled {
        snapshot: Snapshot,
        generation: u64,
    },
    Chose(Action),
    Finished {
        action: Action,
        error: Option<String>,
    },
    /// The settings dialog was saved.
    SettingsSaved {
        settings: Settings,
        launch_at_login: LaunchAtLogin,
    },
    /// What is registered now, after an attempt to change it; `None` if that could not
    /// be read back.
    LaunchAtLoginChanged(Option<LaunchAtLogin>),
    /// The tray icon itself was clicked (not its menu).
    TrayClicked,
    /// Something changed outside the tray's own commands; look at the daemon again.
    Refresh,
    /// A background step (opening a dialog, saving settings) failed.
    Failed(String),
    Terminate,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Run the action's side effect on a worker thread.
    Spawn(Action),
    Open(Dialog),
    /// Poll the daemon now rather than at the next interval.
    Poll,
    /// Make the poller use the CLI path, home and interval from these settings,
    /// tagging its polls with the generation.
    Reconfigure(Settings, u64),
    Persist(Settings),
    /// Register the mode with the OS on a worker thread (it may wait for a UAC prompt).
    SetLaunchAtLogin(LaunchAtLogin),
    Exit,
}

fn register(state: &mut AppState, effects: &mut Vec<Effect>, mode: LaunchAtLogin) {
    state.launch_sync = LaunchSync::Applying {
        target: mode,
        queued: None,
    };
    effects.push(Effect::SetLaunchAtLogin(mode));
}

pub fn update(state: &AppState, event: Event) -> (AppState, Vec<Effect>) {
    let mut next = state.clone();
    let mut effects = Vec::new();
    match event {
        Event::Polled {
            snapshot,
            generation,
        } if generation == next.generation => {
            next.snapshot = Some(snapshot);
            if !next.bootstrapped {
                next.bootstrapped = true;
                // Quitting owns the daemon, even before the first poll.
                if next.quit == Quit::No
                    && next.settings.auto_start_daemon
                    && next.observed() == Some(Status::Stopped)
                {
                    dispatch(&mut next, &mut effects, Action::Start);
                }
            }
        }
        Event::Polled { .. } => {}
        Event::Chose(action) => choose(&mut next, &mut effects, action),
        Event::Finished { action, error } => {
            next.last_error = error;
            // Only daemon commands change what there is to observe.
            if action.busy_status().is_some() {
                next.busy = None;
                if next.quit == Quit::Daemon {
                    // The command that delayed shutdown is done; stop the daemon unless that
                    // was the stop itself (a failed stop must not keep the tray alive).
                    stop_and_exit(&mut next, &mut effects, action);
                } else {
                    effects.push(Effect::Poll);
                }
            }
        }
        Event::SettingsSaved {
            settings,
            launch_at_login,
        } => {
            if (&settings.cli_path, &settings.home)
                != (&next.settings.cli_path, &next.settings.home)
            {
                // Everything observed so far belongs to the previous target.
                next.generation += 1;
                next.snapshot = None;
            }
            next.settings = settings.clone();
            effects.extend([
                Effect::Persist(settings.clone()),
                Effect::Reconfigure(settings, next.generation),
            ]);
            match &mut next.launch_sync {
                LaunchSync::Applying { target, queued } => {
                    *queued = (launch_at_login != *target).then_some(launch_at_login);
                }
                LaunchSync::Idle if next.launch_at_login != Some(launch_at_login) => {
                    register(&mut next, &mut effects, launch_at_login);
                }
                LaunchSync::Idle => {}
            }
        }
        Event::LaunchAtLoginChanged(readback) => {
            // Unreadable, nothing is known: the last mode read may be gone, so the next save
            // is registered whatever it is.
            next.launch_at_login = readback;
            let queued = match next.launch_sync {
                LaunchSync::Applying { queued, .. } => queued,
                LaunchSync::Idle => None,
            };
            next.launch_sync = LaunchSync::Idle;
            // Compared with what is registered now, not what was asked: a declined prompt
            // may already have left the queued mode in place. Unread, it may not have.
            if let Some(queued) = queued.filter(|&q| readback != Some(q)) {
                register(&mut next, &mut effects, queued);
            }
            if next.quit == Quit::Registration {
                exit_when_registered(&next, &mut effects);
            }
        }
        Event::TrayClicked => {
            if let Some(action) = primary_action(&next) {
                choose(&mut next, &mut effects, action);
            }
        }
        Event::Refresh => effects.push(Effect::Poll),
        Event::Failed(message) => next.last_error = Some(message),
        Event::Terminate => begin_quit(&mut next, &mut effects),
    }
    (next, effects)
}

/// What a left-click on the tray icon does: the most useful next step for the daemon's state.
pub fn primary_action(state: &AppState) -> Option<Action> {
    match state.snapshot.as_ref().filter(|_| state.busy.is_none())? {
        Snapshot::Known(daemon) if daemon.web_ui_url().is_some() => Some(Action::OpenWebUi),
        Snapshot::Known(Daemon {
            state: State::Stopped,
            ..
        }) => Some(Action::Start),
        Snapshot::Unavailable(_) => Some(Action::OpenSettings),
        Snapshot::Known(_) => None,
    }
}

fn choose(next: &mut AppState, effects: &mut Vec<Effect>, action: Action) {
    if let Some(dialog) = action.dialog() {
        effects.push(Effect::Open(dialog));
        return;
    }
    match action {
        Action::Quit => begin_quit(next, effects),
        // Quitting owns the daemon from here: a start now would outlive the tray.
        _ if (next.busy.is_some() || next.quit != Quit::No) && action.busy_status().is_some() => {}
        _ => dispatch(next, effects, action),
    }
}

fn dispatch(next: &mut AppState, effects: &mut Vec<Effect>, action: Action) {
    next.busy = action.busy_status().or(next.busy);
    next.last_error = None;
    effects.push(Effect::Spawn(action));
}

fn begin_quit(next: &mut AppState, effects: &mut Vec<Effect>) {
    if next.quit != Quit::No {
        return;
    }
    next.quit = Quit::Daemon;
    // A running command must finish first: stopping concurrently would race with it.
    // `Finished` continues the shutdown.
    if next.busy.is_some() {
        return;
    }
    let may_be_up = matches!(next.observed(), Some(Status::Running | Status::Starting));
    if may_be_up {
        stop_and_exit(next, effects, Action::Quit);
    } else {
        daemon_done(next, effects);
    }
}

/// Shutdown step after `after` (the command that just ended, or `Quit` if none was
/// running): stop the daemon if configured and not just stopped, else exit.
fn stop_and_exit(next: &mut AppState, effects: &mut Vec<Effect>, after: Action) {
    if next.settings.auto_stop_daemon && after != Action::Stop {
        next.busy = Some(Status::Stopping);
        effects.push(Effect::Spawn(Action::Stop));
    } else {
        daemon_done(next, effects);
    }
}

/// The daemon needs nothing more before the tray exits.
fn daemon_done(next: &mut AppState, effects: &mut Vec<Effect>) {
    next.quit = Quit::Registration;
    exit_when_registered(next, effects);
}

fn exit_when_registered(next: &AppState, effects: &mut Vec<Effect>) {
    if next.launch_sync == LaunchSync::Idle {
        effects.push(Effect::Exit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(status: Status, web_ui_enabled: bool) -> Snapshot {
        let state = match status {
            Status::Running => State::Running {
                endpoint: crate::rpc::Endpoint::parse("127.0.0.1:6767").unwrap(),
                relay_enabled: false,
            },
            Status::Starting => State::Starting,
            Status::Stopped => State::Stopped,
            Status::Unavailable => return Snapshot::Unavailable("broken".into()),
            _ => unreachable!("not observable"),
        };
        Snapshot::Known(Daemon {
            config: crate::home::Config {
                listen: "127.0.0.1:6767".into(),
                relay_enabled: false,
                web_ui_enabled,
                log_path: "/tmp/daemon.log".into(),
            },
            state,
        })
    }

    fn snapshot(status: Status) -> Snapshot {
        known(status, false)
    }

    fn polled(status: Status) -> Event {
        Event::Polled {
            snapshot: snapshot(status),
            generation: 0,
        }
    }

    fn state(settings: Settings) -> AppState {
        AppState::new(settings, Some(LaunchAtLogin::Off))
    }

    #[test]
    fn first_poll_autostarts_a_stopped_daemon_once() {
        let (s, fx) = update(&state(Settings::default()), polled(Status::Stopped));
        assert_eq!(fx, [Effect::Spawn(Action::Start)]);
        assert_eq!(s.status(), Status::Starting);

        let (s, _) = update(
            &s,
            Event::Finished {
                action: Action::Start,
                error: None,
            },
        );
        let (_, fx) = update(&s, polled(Status::Stopped));
        assert!(fx.is_empty(), "only the first poll auto-starts");
    }

    #[test]
    fn first_poll_leaves_running_daemon_alone_or_respects_setting() {
        let (_, fx) = update(&state(Settings::default()), polled(Status::Running));
        assert!(fx.is_empty());
        let off = Settings {
            auto_start_daemon: false,
            ..Settings::default()
        };
        let (_, fx) = update(&state(off), polled(Status::Stopped));
        assert!(fx.is_empty());
    }

    #[test]
    fn quit_stops_daemon_then_exits_when_configured() {
        let (s, _) = update(&state(Settings::default()), polled(Status::Running));
        let (s, fx) = update(&s, Event::Chose(Action::Quit));
        assert_eq!(fx, [Effect::Spawn(Action::Stop)]);
        let (_, fx) = update(
            &s,
            Event::Finished {
                action: Action::Stop,
                error: Some("boom".into()),
            },
        );
        assert_eq!(fx, [Effect::Exit], "exits even if the stop failed");
    }

    #[test]
    fn quit_exits_immediately_without_auto_stop() {
        let settings = Settings {
            auto_stop_daemon: false,
            ..Settings::default()
        };
        let (s, _) = update(&state(settings), polled(Status::Running));
        let (_, fx) = update(&s, Event::Terminate);
        assert_eq!(fx, [Effect::Exit]);
    }

    #[test]
    fn saving_settings_applies_persists_and_reconfigures() {
        let new = Settings {
            auto_stop_daemon: false,
            poll_interval_secs: 9,
            ..Settings::default()
        };
        let event = Event::SettingsSaved {
            settings: new.clone(),
            launch_at_login: LaunchAtLogin::User,
        };
        let (s, fx) = update(&state(Settings::default()), event);
        assert_eq!(s.settings, new);
        assert_eq!(
            fx,
            [
                Effect::Persist(new.clone()),
                Effect::Reconfigure(new, 0),
                Effect::SetLaunchAtLogin(LaunchAtLogin::User)
            ]
        );
    }

    fn saved(state: &AppState, mode: LaunchAtLogin) -> (AppState, Vec<Effect>) {
        update(
            state,
            Event::SettingsSaved {
                settings: state.settings.clone(),
                launch_at_login: mode,
            },
        )
    }

    fn registrations(fx: &[Effect]) -> Vec<Effect> {
        fx.iter()
            .filter(|e| matches!(e, Effect::SetLaunchAtLogin(_)))
            .cloned()
            .collect()
    }

    fn read_back(state: &AppState, mode: Option<LaunchAtLogin>) -> (AppState, Vec<Effect>) {
        update(state, Event::LaunchAtLoginChanged(mode))
    }

    #[test]
    fn launch_at_login_is_registered_only_when_its_mode_changes() {
        use LaunchAtLogin::*;
        let s = AppState::new(Settings::default(), Some(User));
        assert_eq!(registrations(&saved(&s, User).1), []);
        let (s, fx) = saved(&s, Admin);
        assert_eq!(registrations(&fx), [Effect::SetLaunchAtLogin(Admin)]);
        assert_eq!(s.launch_at_login, Some(User), "until it is registered");

        // A declined UAC prompt leaves the user entry in place; the tray shows that.
        let (s, fx) = read_back(&s, Some(User));
        assert_eq!((s.launch_at_login, fx), (Some(User), vec![]));
        let (s, _) = saved(&s, Admin);
        let (s, _) = read_back(&s, Some(Admin));
        assert_eq!(s.launch_at_login, Some(Admin));
        let (_, fx) = saved(&s, Off);
        assert_eq!(registrations(&fx), [Effect::SetLaunchAtLogin(Off)]);
    }

    #[test]
    fn launch_at_login_registers_one_mode_at_a_time_and_the_latest_last() {
        use LaunchAtLogin::*;
        let s = AppState::new(Settings::default(), Some(Off));
        let (s, fx) = saved(&s, Admin);
        assert_eq!(registrations(&fx), [Effect::SetLaunchAtLogin(Admin)]);
        let (s, _) = saved(&s, User);
        let (s, fx) = saved(&s, Off);
        assert_eq!(registrations(&fx), [], "queued while Admin is in flight");
        assert_eq!(
            (s.launch_at_login, s.desired_launch_at_login()),
            (Some(Off), Off)
        );

        let (s, fx) = read_back(&s, Some(Admin));
        assert_eq!(fx, [Effect::SetLaunchAtLogin(Off)]);
        assert_eq!(
            (s.launch_at_login, s.desired_launch_at_login()),
            (Some(Admin), Off)
        );
        let (s, _) = saved(&s, User);
        let (s, fx) = read_back(&s, Some(Off));
        assert_eq!(fx, [Effect::SetLaunchAtLogin(User)]);
        let (s, fx) = read_back(&s, Some(User));
        assert_eq!((s.desired_launch_at_login(), fx), (User, vec![]));

        // Saving the in-flight mode again drops the queued one; if the OS already has
        // the queued mode once the worker finishes (a declined prompt), nothing runs.
        let (s, _) = saved(&s, Admin);
        let (s, _) = saved(&s, Off);
        let (s, _) = saved(&s, Admin);
        assert_eq!(s.desired_launch_at_login(), Admin);
        let (s, fx) = read_back(&s, Some(Admin));
        assert_eq!(fx, []);
        let (s, _) = saved(&s, User);
        let (s, _) = saved(&s, Admin);
        let (s, fx) = read_back(&s, Some(Admin));
        assert_eq!((s.desired_launch_at_login(), fx), (Admin, vec![]));
    }

    /// A readback that fails says nothing about what is registered: the mode becomes
    /// unknown, and whatever is saved or queued next is registered.
    #[test]
    fn an_unreadable_registration_is_not_taken_for_off() {
        use LaunchAtLogin::*;
        let s = AppState::new(Settings::default(), Some(Off));
        let (s, _) = saved(&s, Admin);
        let (s, fx) = read_back(&s, None);
        assert_eq!((s.launch_at_login, fx), (None, vec![]));
        assert_eq!(s.desired_launch_at_login(), Off, "shown as off");
        let (s, fx) = saved(&s, Off);
        assert_eq!(
            registrations(&fx),
            [Effect::SetLaunchAtLogin(Off)],
            "Admin may be there"
        );
        let (s, _) = read_back(&s, Some(Off));

        let (s, _) = saved(&s, Admin);
        let (s, _) = saved(&s, Off);
        let (s, fx) = read_back(&s, None);
        assert_eq!(fx, [Effect::SetLaunchAtLogin(Off)], "the queued Off runs");
        assert_eq!(s.desired_launch_at_login(), Off);

        // Unknown from the start: any mode saved is registered, and Settings shows off.
        let s = AppState::new(Settings::default(), None);
        assert_eq!(s.desired_launch_at_login(), Off);
        assert_eq!(
            registrations(&saved(&s, Off).1),
            [Effect::SetLaunchAtLogin(Off)]
        );
    }

    /// Quitting must not cut a registration off halfway, nor drop the one queued after it.
    #[test]
    fn quit_waits_for_launch_at_login_to_be_registered() {
        use LaunchAtLogin::*;
        let settings = Settings {
            auto_start_daemon: false,
            ..Settings::default()
        };
        let (s, _) = update(
            &AppState::new(settings, Some(User)),
            polled(Status::Stopped),
        );
        let (s, fx) = saved(&s, Admin);
        assert_eq!(registrations(&fx), [Effect::SetLaunchAtLogin(Admin)]);
        let (s, _) = saved(&s, Off);
        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(
            fx,
            [],
            "the daemon is stopped, but Admin is being registered"
        );
        let (s, fx) = update(&s, Event::Chose(Action::Start));
        assert_eq!(fx, [], "no daemon command once quitting");
        let (s, fx) = read_back(&s, Some(Admin));
        assert_eq!(fx, [Effect::SetLaunchAtLogin(Off)], "then the queued Off");
        let (_, fx) = read_back(&s, Some(Off));
        assert_eq!(fx, [Effect::Exit]);
    }

    /// Quit before the first poll: the poll must not start the daemon it finds stopped.
    #[test]
    fn quit_before_the_first_poll_does_not_start_the_daemon() {
        use LaunchAtLogin::*;
        let s = AppState::new(Settings::default(), Some(User));
        let (s, _) = saved(&s, Admin);
        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(fx, [], "Admin is being registered");
        let (s, fx) = update(&s, polled(Status::Stopped));
        assert_eq!(fx, [], "no auto-start while quitting");
        assert_eq!(s.status(), Status::Stopped);
        let (_, fx) = read_back(&s, Some(Admin));
        assert_eq!(fx, [Effect::Exit]);
    }

    /// Both have to finish, in either order: the daemon's stop and the registration.
    #[test]
    fn quit_waits_for_both_the_daemon_and_launch_at_login() {
        use LaunchAtLogin::*;
        let stopped = Event::Finished {
            action: Action::Stop,
            error: None,
        };
        let (s, _) = update(&state(Settings::default()), polled(Status::Running));
        let (s, _) = saved(&s, User);
        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(fx, [Effect::Spawn(Action::Stop)]);

        let (a, fx) = update(&s, stopped.clone());
        assert_eq!(fx, [], "still registering");
        assert_eq!(read_back(&a, Some(User)).1, [Effect::Exit]);

        let (b, fx) = read_back(&s, Some(User));
        assert_eq!(fx, [], "still stopping");
        assert_eq!(update(&b, stopped).1, [Effect::Exit]);
    }

    #[test]
    fn dialog_actions_open_dialogs_without_going_busy() {
        let (s, fx) = update(
            &state(Settings::default()),
            Event::Chose(Action::SetPassword),
        );
        assert_eq!(fx, [Effect::Open(Dialog::Password)]);
        assert_eq!(s.busy, None);
    }

    fn with_status(status: Status, web_ui_enabled: bool) -> AppState {
        let mut state = state(Settings::default());
        state.snapshot = Some(known(status, web_ui_enabled));
        state
    }

    #[test]
    fn clicking_the_icon_does_the_most_useful_thing() {
        let click = |s: &AppState| update(s, Event::TrayClicked).1;
        assert_eq!(
            click(&with_status(Status::Running, true)),
            [Effect::Spawn(Action::OpenWebUi)]
        );
        assert_eq!(
            click(&with_status(Status::Stopped, true)),
            [Effect::Spawn(Action::Start)]
        );
        assert_eq!(
            click(&with_status(Status::Unavailable, false)),
            [Effect::Open(Dialog::Settings)]
        );
        assert!(click(&with_status(Status::Running, false)).is_empty());
        assert!(
            click(&state(Settings::default())).is_empty(),
            "nothing before the first poll"
        );
        let (busy, _) = update(
            &with_status(Status::Stopped, true),
            Event::Chose(Action::Start),
        );
        assert!(click(&busy).is_empty(), "nothing while a command runs");
    }

    #[test]
    fn enabling_webui_opens_the_daemon_dialog_ticked() {
        let (_, fx) = update(
            &state(Settings::default()),
            Event::Chose(Action::EnableWebUi),
        );
        assert_eq!(
            fx,
            [Effect::Open(Dialog::Daemon {
                enable_web_ui: true
            })]
        );
    }

    #[test]
    fn ignores_daemon_commands_while_busy() {
        let (s, _) = update(&state(Settings::default()), Event::Chose(Action::Restart));
        let (_, fx) = update(&s, Event::Chose(Action::Stop));
        assert!(fx.is_empty());
    }

    #[test]
    fn quit_while_busy_waits_for_the_command_before_stopping() {
        let (s, _) = update(&state(Settings::default()), polled(Status::Running));
        let (s, _) = update(&s, Event::Chose(Action::Restart));
        let (s, fx) = update(&s, Event::Chose(Action::Quit));
        assert!(fx.is_empty(), "no concurrent stop");
        let (s, fx) = update(
            &s,
            Event::Finished {
                action: Action::Restart,
                error: None,
            },
        );
        assert_eq!(fx, [Effect::Spawn(Action::Stop)]);
        let (_, fx) = update(
            &s,
            Event::Finished {
                action: Action::Stop,
                error: None,
            },
        );
        assert_eq!(fx, [Effect::Exit]);
    }

    #[test]
    fn quit_while_stopping_exits_without_a_second_stop() {
        let (s, _) = update(&state(Settings::default()), polled(Status::Running));
        let (s, _) = update(&s, Event::Chose(Action::Stop));
        let (s, _) = update(&s, Event::Chose(Action::Quit));
        let (_, fx) = update(
            &s,
            Event::Finished {
                action: Action::Stop,
                error: None,
            },
        );
        assert_eq!(fx, [Effect::Exit]);
    }

    #[test]
    fn changing_the_target_drops_stale_observations() {
        let (s, _) = update(&state(Settings::default()), polled(Status::Running));
        let same = Settings {
            poll_interval_secs: 9,
            ..Settings::default()
        };
        let (kept, _) = update(
            &s,
            Event::SettingsSaved {
                settings: same,
                launch_at_login: LaunchAtLogin::Off,
            },
        );
        assert!(kept.snapshot.is_some());

        let moved = Settings {
            home: Some("/elsewhere".into()),
            ..Settings::default()
        };
        let (s, fx) = update(
            &s,
            Event::SettingsSaved {
                settings: moved.clone(),
                launch_at_login: LaunchAtLogin::Off,
            },
        );
        assert_eq!(s.snapshot, None);
        assert!(fx.contains(&Effect::Reconfigure(moved, 1)));
        let (s, _) = update(&s, polled(Status::Running)); // generation 0: stale
        assert_eq!(s.snapshot, None);
        let fresh = Event::Polled {
            snapshot: snapshot(Status::Stopped),
            generation: 1,
        };
        assert!(update(&s, fresh).0.snapshot.is_some());
    }

    #[test]
    fn only_daemon_commands_trigger_a_poll_when_finished() {
        let finished = |action| {
            update(
                &with_status(Status::Running, true),
                Event::Finished {
                    action,
                    error: None,
                },
            )
            .1
        };
        for action in [Action::OpenWebUi, Action::OpenDaemonConfig, Action::OpenLog] {
            assert!(finished(action).is_empty(), "{action:?} changes nothing");
        }
        for action in [Action::Start, Action::Stop, Action::Restart, Action::Reload] {
            assert_eq!(finished(action), [Effect::Poll], "{action:?}");
        }
    }

    #[test]
    fn a_read_only_action_finishing_does_not_end_a_pending_quit() {
        let (s, _) = update(&state(Settings::default()), polled(Status::Running));
        let (s, _) = update(&s, Event::Chose(Action::Restart));
        let (s, _) = update(&s, Event::Chose(Action::Quit));
        let (s, fx) = update(
            &s,
            Event::Finished {
                action: Action::OpenLog,
                error: None,
            },
        );
        assert!(fx.is_empty());
        assert_eq!(s.busy, Some(Status::Restarting));
    }

    #[test]
    fn failures_surface_in_the_menu() {
        let (s, _) = update(&state(Settings::default()), Event::Failed("nope".into()));
        assert_eq!(s.last_error.as_deref(), Some("nope"));
    }
}
