//! Application state and its pure transition function.
//! `update` performs no I/O: it returns `Effect`s for the event loop to run.

use crate::{
    actions::{Action, Dialog, External, Intent, LifecycleCommand},
    autostart::LaunchAtLogin,
    config::Settings,
    daemon::{Daemon, Snapshot, State, Status},
    daemon_config::Edit,
    password::Password,
};

/// The daemon the tray is looking at: its CLI path and home. A new one is issued whenever
/// either changes; polls, dialogs and requests tagged with an older one concern a
/// different daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TargetId(u64);

impl TargetId {
    fn next(self) -> TargetId {
        TargetId(self.0 + 1)
    }
}

/// Numbers the polls `update` asks for. The poller tags each observation with the newest
/// request it had received before the observation began, so one tagged `r` or later began
/// after request `r` was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Revision(u64);

impl Revision {
    fn next(self) -> Revision {
        Revision(self.0 + 1)
    }
}

/// A change to the daemon or its config made by the tray. At most one runs at a time
/// (`AppState::in_flight`), whoever asked for it.
#[derive(Debug, PartialEq)]
pub enum Mutation {
    Command(LifecycleCommand),
    SavePassword(Password),
    /// Edits from the daemon settings dialog, saved all or nothing.
    ApplyConfig(Vec<Edit>),
    /// `paseo daemon pair --relay`: turns the relay on and fetches a pairing offer.
    EnableRelay,
}

/// A `Mutation` without its payload: what `AppState` keeps of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationKind {
    Start,
    Stop,
    Restart,
    Reload,
    SavePassword,
    ApplyConfig,
    EnableRelay,
}

impl From<LifecycleCommand> for MutationKind {
    fn from(command: LifecycleCommand) -> MutationKind {
        match command {
            LifecycleCommand::Start => MutationKind::Start,
            LifecycleCommand::Stop => MutationKind::Stop,
            LifecycleCommand::Restart => MutationKind::Restart,
            LifecycleCommand::Reload => MutationKind::Reload,
        }
    }
}

impl Mutation {
    pub fn kind(&self) -> MutationKind {
        match self {
            Mutation::Command(command) => (*command).into(),
            Mutation::SavePassword(_) => MutationKind::SavePassword,
            Mutation::ApplyConfig(_) => MutationKind::ApplyConfig,
            Mutation::EnableRelay => MutationKind::EnableRelay,
        }
    }
}

/// Ownership of the mutation slot: what runs, against which target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InFlight {
    pub target: TargetId,
    pub kind: MutationKind,
}

/// A mutation has finished, and no observation since shows its effect: only one from a
/// poll tagged `revision` or later can.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Barrier {
    revision: Revision,
    after: MutationKind,
}

/// Holds no secret: a password travels only inside a `Mutation`, which this never keeps.
#[derive(Debug, Clone, PartialEq)]
pub struct AppState {
    pub settings: Settings,
    /// The latest observation of `target`; `None` until its first poll completes.
    pub snapshot: Option<Snapshot>,
    /// The mutation running, if any.
    pub in_flight: Option<InFlight>,
    barrier: Option<Barrier>,
    /// The newest poll asked for.
    polls: Revision,
    /// What the OS has registered, as last read back; `None` while no readback has
    /// succeeded.
    pub launch_at_login: Option<LaunchAtLogin>,
    launch_sync: LaunchSync,
    pub last_error: Option<String>,
    pub target: TargetId,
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
    /// Waiting for the daemon: the mutation running, the observation after it, or the stop.
    Daemon,
    /// The daemon is dealt with; waiting for launch at login to be registered.
    Registration,
}

pub const RETARGET_REFUSED: &str = "The CLI path and daemon home cannot change while a \
                                    daemon command or save runs, or while the tray quits. \
                                    Nothing was saved.";

impl AppState {
    pub fn new(settings: Settings, launch_at_login: Option<LaunchAtLogin>) -> Self {
        Self {
            settings,
            snapshot: None,
            in_flight: None,
            barrier: None,
            polls: Revision::default(),
            launch_at_login,
            launch_sync: LaunchSync::Idle,
            last_error: None,
            target: TargetId::default(),
            bootstrapped: false,
            quit: Quit::No,
        }
    }

    /// What the daemon is doing, for decisions: `None` before the first poll and while the
    /// effect of a finished mutation has not been observed yet.
    pub fn observed(&self) -> Option<Status> {
        self.current().map(Snapshot::status)
    }

    fn current(&self) -> Option<&Snapshot> {
        self.snapshot.as_ref().filter(|_| self.barrier.is_none())
    }

    /// The mutation running, or else the finished one whose effect is not observed yet.
    pub fn activity(&self) -> Option<MutationKind> {
        (self.in_flight.map(|f| f.kind)).or(self.barrier.map(|b| b.after))
    }

    /// A mutation of `target` may start now: it is the current target, the slot is free and
    /// the tray is not quitting (quitting owns the daemon: a start now would outlive it).
    pub fn accepts_mutation(&self, target: TargetId) -> bool {
        target == self.target && self.in_flight.is_none() && self.quit == Quit::No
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

#[derive(Debug)]
pub enum Event {
    Polled {
        target: TargetId,
        revision: Revision,
        snapshot: Snapshot,
    },
    Chose(Action),
    /// A dialog asks to change the daemon it was opened for.
    Request {
        target: TargetId,
        mutation: Mutation,
    },
    /// A dialog asks to open something of the daemon it was opened for.
    OpenExternal {
        target: TargetId,
        external: External,
    },
    /// A mutation's worker is done, whatever became of the dialog that asked for it.
    Mutated {
        target: TargetId,
        kind: MutationKind,
        error: Option<String>,
    },
    /// The poller has stopped (its thread ended, or can no longer be reached), for this
    /// reason: no observation will come again.
    PollerStopped(String),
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
    /// A background step (opening a dialog, saving settings) failed.
    Failed(String),
    Terminate,
}

#[derive(Debug, PartialEq)]
pub enum Effect {
    /// Run the mutation against `target` on a worker thread, which reports
    /// `Event::Mutated` whether or not a dialog is left to show the outcome.
    Mutate {
        target: TargetId,
        mutation: Mutation,
    },
    /// Open with the system handler.
    OpenExternal(External),
    Open(Dialog),
    /// Poll the daemon now, tagging the observation with this revision.
    Poll(Revision),
    /// Make the poller use the CLI path, home and interval from these settings,
    /// tagging its polls with the target.
    Reconfigure(Settings, TargetId),
    Persist(Settings),
    /// The settings were accepted: close their dialog.
    CloseSettings,
    /// The settings were refused, for this reason: their dialog stays open and says so.
    RefuseSettings(&'static str),
    /// Register the mode with the OS on a worker thread (it may wait for a UAC prompt).
    SetLaunchAtLogin(LaunchAtLogin),
    Exit,
}

pub fn update(state: &AppState, event: Event) -> (AppState, Vec<Effect>) {
    let mut next = state.clone();
    let mut effects = Vec::new();
    match event {
        Event::Polled {
            target,
            revision,
            snapshot,
        } if target == next.target => {
            next.snapshot = Some(snapshot);
            if next.barrier.is_some_and(|b| revision >= b.revision) {
                next.barrier = None;
            }
            bootstrap(&mut next, &mut effects);
            settle_daemon(&mut next, &mut effects);
        }
        Event::Polled { .. } => {}
        Event::Chose(action) => choose(&mut next, &mut effects, action),
        Event::Request { target, mutation } => request(&mut next, &mut effects, target, mutation),
        Event::OpenExternal { target, external } if target == next.target => {
            effects.push(Effect::OpenExternal(external));
        }
        Event::OpenExternal { .. } => {}
        // Only the mutation that owns the slot can release it. The target cannot change
        // while one runs, so a match is also of the current target.
        Event::Mutated {
            target,
            kind,
            error,
        } if next.in_flight == Some(InFlight { target, kind }) => {
            finished(&mut next, &mut effects, kind, error);
        }
        Event::Mutated { .. } => {}
        Event::PollerStopped(reason) => {
            // Nothing waits for a poll that cannot come; what cannot be observed is
            // unavailable, never stopped.
            next.snapshot = Some(Snapshot::Unavailable(reason));
            next.barrier = None;
            bootstrap(&mut next, &mut effects);
            settle_daemon(&mut next, &mut effects);
        }
        Event::SettingsSaved {
            settings,
            launch_at_login,
        } => save_settings(&mut next, &mut effects, settings, launch_at_login),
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
        Event::Failed(message) => next.last_error = Some(message),
        Event::Terminate => begin_quit(&mut next, &mut effects),
    }
    (next, effects)
}

/// What a left-click on the tray icon does: the most useful next step for the daemon's state.
pub fn primary_action(state: &AppState) -> Option<Action> {
    match state.current().filter(|_| state.in_flight.is_none())? {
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
    match action.intent() {
        Intent::Open(dialog) => effects.push(Effect::Open(dialog)),
        Intent::Command(command) => {
            let target = next.target;
            request(next, effects, target, Mutation::Command(command));
        }
        Intent::OpenExternal(external) => effects.push(Effect::OpenExternal(external)),
        Intent::Quit => begin_quit(next, effects),
    }
}

/// A mutation asked for from the menu or a dialog. One for another target, or made while
/// another runs or the tray quits, is dropped: the UI offers none of these, so only a
/// request already queued when the state changed gets here.
fn request(next: &mut AppState, effects: &mut Vec<Effect>, target: TargetId, mutation: Mutation) {
    if next.accepts_mutation(target) {
        start(next, effects, mutation);
    }
}

/// Takes the slot. Callers have checked it is free.
fn start(next: &mut AppState, effects: &mut Vec<Effect>, mutation: Mutation) {
    let target = next.target;
    next.in_flight = Some(InFlight {
        target,
        kind: mutation.kind(),
    });
    next.last_error = None;
    effects.push(Effect::Mutate { target, mutation });
}

fn finished(
    next: &mut AppState,
    effects: &mut Vec<Effect>,
    kind: MutationKind,
    error: Option<String>,
) {
    next.in_flight = None;
    next.last_error = error;
    if next.quit == Quit::Daemon && kind == MutationKind::Stop {
        // The one stop attempt, the tray's or the user's: even a failed one ends the wait,
        // or the tray could never quit.
        daemon_done(next, effects);
        return;
    }
    // A clean exit is not an observation, nor is an earlier poll: what the daemon does now
    // comes from a poll that begins after this, and decisions wait for it.
    next.polls = next.polls.next();
    next.barrier = Some(Barrier {
        revision: next.polls,
        after: kind,
    });
    effects.push(Effect::Poll(next.polls));
    settle_daemon(next, effects);
}

/// Auto-start, once: on the first current observation with nothing running.
fn bootstrap(next: &mut AppState, effects: &mut Vec<Effect>) {
    if next.bootstrapped || next.in_flight.is_some() {
        return;
    }
    let Some(status) = next.observed() else {
        return;
    };
    next.bootstrapped = true;
    // Quitting owns the daemon, even before the first poll.
    if next.quit == Quit::No && next.settings.auto_start_daemon && status == Status::Stopped {
        start(next, effects, Mutation::Command(LifecycleCommand::Start));
    }
}

fn save_settings(
    next: &mut AppState,
    effects: &mut Vec<Effect>,
    settings: Settings,
    launch_at_login: LaunchAtLogin,
) {
    let retarget =
        (&settings.cli_path, &settings.home) != (&next.settings.cli_path, &next.settings.home);
    if retarget {
        if next.in_flight.is_some() || next.quit != Quit::No {
            // The running command, or the shutdown, belongs to this target: switching now
            // would let its completion act on the next one. The dialog keeps the refusal in
            // view, where the completion cannot clear it as it would the menu's error.
            effects.push(Effect::RefuseSettings(RETARGET_REFUSED));
            return;
        }
        // Everything known about the previous target goes with it; its dialogs close.
        next.target = next.target.next();
        next.snapshot = None;
        next.barrier = None;
        next.last_error = None;
    }
    next.settings = settings.clone();
    effects.extend([
        Effect::CloseSettings,
        Effect::Persist(settings.clone()),
        Effect::Reconfigure(settings, next.target),
    ]);
    match &mut next.launch_sync {
        LaunchSync::Applying { target, queued } => {
            *queued = (launch_at_login != *target).then_some(launch_at_login);
        }
        LaunchSync::Idle if next.launch_at_login != Some(launch_at_login) => {
            register(next, effects, launch_at_login);
        }
        LaunchSync::Idle => {}
    }
}

fn register(state: &mut AppState, effects: &mut Vec<Effect>, mode: LaunchAtLogin) {
    state.launch_sync = LaunchSync::Applying {
        target: mode,
        queued: None,
    };
    effects.push(Effect::SetLaunchAtLogin(mode));
}

fn begin_quit(next: &mut AppState, effects: &mut Vec<Effect>) {
    if next.quit == Quit::No {
        next.quit = Quit::Daemon;
        settle_daemon(next, effects);
    }
}

/// While quitting, deals with the daemon once nothing runs (stopping concurrently would race
/// with it): stops it if configured to and a current observation says it may be up, else
/// lets the tray exit. Called again by whatever it waits for: `Mutated` or `Polled`.
fn settle_daemon(next: &mut AppState, effects: &mut Vec<Effect>) {
    if next.quit != Quit::Daemon || next.in_flight.is_some() {
        return;
    }
    if !next.settings.auto_stop_daemon {
        daemon_done(next, effects);
    } else if next.barrier.is_none() {
        // Before the first poll nothing is known, and an unavailable daemon is not known
        // to be up: neither is stopped.
        if matches!(next.observed(), Some(Status::Running | Status::Starting)) {
            start(next, effects, Mutation::Command(LifecycleCommand::Stop));
        } else {
            daemon_done(next, effects);
        }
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
    use LifecycleCommand as C;

    const A: TargetId = TargetId(0);
    const B: TargetId = TargetId(1);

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

    /// A poll of target A that began before any poll was asked for.
    fn polled(status: Status) -> Event {
        polled_at(A, Revision(0), status)
    }

    fn polled_at(target: TargetId, revision: Revision, status: Status) -> Event {
        Event::Polled {
            target,
            revision,
            snapshot: snapshot(status),
        }
    }

    /// A poll of the current target that began after every request so far.
    fn fresh(state: &AppState, status: Status) -> Event {
        polled_at(state.target, state.polls, status)
    }

    fn state(settings: Settings) -> AppState {
        AppState::new(settings, Some(LaunchAtLogin::Off))
    }

    fn running() -> AppState {
        update(&state(Settings::default()), polled(Status::Running)).0
    }

    fn run_on(target: TargetId, command: LifecycleCommand) -> Effect {
        Effect::Mutate {
            target,
            mutation: Mutation::Command(command),
        }
    }

    fn run(command: LifecycleCommand) -> Effect {
        run_on(A, command)
    }

    fn password() -> Password {
        Password::new("s3cret".into()).unwrap()
    }

    fn edits() -> Vec<Edit> {
        vec![Edit::Unset {
            path: "daemon.relay.enabled",
        }]
    }

    fn ask(state: &AppState, target: TargetId, mutation: Mutation) -> (AppState, Vec<Effect>) {
        update(state, Event::Request { target, mutation })
    }

    /// The worker of the mutation in flight reports back.
    fn done(state: &AppState, error: Option<&str>) -> (AppState, Vec<Effect>) {
        let InFlight { target, kind } = state.in_flight.expect("a mutation in flight");
        update(
            state,
            Event::Mutated {
                target,
                kind,
                error: error.map(Into::into),
            },
        )
    }

    fn retarget(state: &AppState, home: &str) -> (AppState, Vec<Effect>) {
        update(
            state,
            Event::SettingsSaved {
                settings: Settings {
                    home: Some(home.into()),
                    ..state.settings.clone()
                },
                launch_at_login: LaunchAtLogin::Off,
            },
        )
    }

    #[test]
    fn first_poll_autostarts_a_stopped_daemon_once() {
        let (s, fx) = update(&state(Settings::default()), polled(Status::Stopped));
        assert_eq!(fx, [run(C::Start)]);
        assert_eq!(s.activity(), Some(MutationKind::Start));

        let (s, fx) = done(&s, None);
        assert_eq!(fx, [Effect::Poll(Revision(1))]);
        let (_, fx) = update(&s, fresh(&s, Status::Stopped));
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

    /// A save before the first poll holds the slot: auto-start waits for it, and for a poll
    /// that shows the daemon after it.
    #[test]
    fn autostart_waits_for_a_mutation_made_before_the_first_poll() {
        let (s, fx) = ask(
            &state(Settings::default()),
            A,
            Mutation::SavePassword(password()),
        );
        assert_eq!(fx.len(), 1);
        let (s, fx) = update(&s, polled(Status::Stopped));
        assert_eq!(fx, [], "the slot is taken");
        let (s, _) = done(&s, None);
        let (s, fx) = update(&s, polled(Status::Stopped));
        assert_eq!(fx, [], "that poll began before the save finished");
        let (_, fx) = update(&s, fresh(&s, Status::Stopped));
        assert_eq!(fx, [run(C::Start)]);
    }

    #[test]
    fn quit_stops_daemon_then_exits_when_configured() {
        let (s, fx) = update(&running(), Event::Chose(Action::Quit));
        assert_eq!(fx, [run(C::Stop)]);
        let (_, fx) = done(&s, Some("boom"));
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
                Effect::CloseSettings,
                Effect::Persist(new.clone()),
                Effect::Reconfigure(new, A),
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

    fn registrations(fx: &[Effect]) -> Vec<LaunchAtLogin> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::SetLaunchAtLogin(mode) => Some(*mode),
                _ => None,
            })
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
        assert_eq!(registrations(&fx), [Admin]);
        assert_eq!(s.launch_at_login, Some(User), "until it is registered");

        // A declined UAC prompt leaves the user entry in place; the tray shows that.
        let (s, fx) = read_back(&s, Some(User));
        assert_eq!((s.launch_at_login, fx), (Some(User), vec![]));
        let (s, _) = saved(&s, Admin);
        let (s, _) = read_back(&s, Some(Admin));
        assert_eq!(s.launch_at_login, Some(Admin));
        let (_, fx) = saved(&s, Off);
        assert_eq!(registrations(&fx), [Off]);
    }

    #[test]
    fn launch_at_login_registers_one_mode_at_a_time_and_the_latest_last() {
        use LaunchAtLogin::*;
        let s = AppState::new(Settings::default(), Some(Off));
        let (s, fx) = saved(&s, Admin);
        assert_eq!(registrations(&fx), [Admin]);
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
        assert_eq!(registrations(&fx), [Off], "Admin may be there");
        let (s, _) = read_back(&s, Some(Off));

        let (s, _) = saved(&s, Admin);
        let (s, _) = saved(&s, Off);
        let (s, fx) = read_back(&s, None);
        assert_eq!(fx, [Effect::SetLaunchAtLogin(Off)], "the queued Off runs");
        assert_eq!(s.desired_launch_at_login(), Off);

        // Unknown from the start: any mode saved is registered, and Settings shows off.
        let s = AppState::new(Settings::default(), None);
        assert_eq!(s.desired_launch_at_login(), Off);
        assert_eq!(registrations(&saved(&s, Off).1), [Off]);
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
        assert_eq!(registrations(&fx), [Admin]);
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
        assert_eq!(s.observed(), Some(Status::Stopped));
        let (_, fx) = read_back(&s, Some(Admin));
        assert_eq!(fx, [Effect::Exit]);
    }

    /// Both have to finish, in either order: the daemon's stop and the registration.
    #[test]
    fn quit_waits_for_both_the_daemon_and_launch_at_login() {
        use LaunchAtLogin::*;
        let (s, _) = saved(&running(), User);
        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(fx, [run(C::Stop)]);

        let (a, fx) = done(&s, None);
        assert_eq!(fx, [], "still registering");
        assert_eq!(read_back(&a, Some(User)).1, [Effect::Exit]);

        let (b, fx) = read_back(&s, Some(User));
        assert_eq!(fx, [], "still stopping");
        assert_eq!(done(&b, None).1, [Effect::Exit]);
    }

    /// A save in flight, then quitting, with a registration still running: the daemon waits
    /// for the save and a fresh look, the exit for the registration too.
    #[test]
    fn quit_drains_a_mutation_and_a_registration() {
        use LaunchAtLogin::*;
        let (s, _) = saved(&running(), User);
        let (s, _) = ask(&s, A, Mutation::SavePassword(password()));
        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(fx, []);
        let (s, fx) = done(&s, None);
        assert_eq!(fx, [Effect::Poll(Revision(1))]);
        let (s, fx) = update(&s, fresh(&s, Status::Running));
        assert_eq!(fx, [run(C::Stop)]);
        let (s, fx) = done(&s, None);
        assert_eq!(fx, [], "still registering");
        assert_eq!(read_back(&s, Some(User)).1, [Effect::Exit]);
    }

    #[test]
    fn dialog_actions_open_dialogs_without_taking_the_slot() {
        let (s, fx) = update(
            &state(Settings::default()),
            Event::Chose(Action::SetPassword),
        );
        assert_eq!(fx, [Effect::Open(Dialog::Password)]);
        assert_eq!(s.in_flight, None);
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
            [Effect::OpenExternal(External::WebUi)]
        );
        assert_eq!(click(&with_status(Status::Stopped, true)), [run(C::Start)]);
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
        let (settling, _) = done(&busy, None);
        assert!(
            click(&settling).is_empty(),
            "nothing until the daemon is seen after it"
        );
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
    fn opening_external_things_changes_nothing() {
        let s = running();
        for (action, external) in [
            (Action::OpenWebUi, External::WebUi),
            (Action::OpenDaemonConfig, External::DaemonConfig),
            (Action::OpenLog, External::Log),
        ] {
            let (next, fx) = update(&s, Event::Chose(action));
            assert_eq!(fx, [Effect::OpenExternal(external)]);
            assert_eq!(next, s);
        }
    }

    #[test]
    fn ignores_daemon_commands_while_busy() {
        let (s, _) = update(&state(Settings::default()), Event::Chose(Action::Restart));
        let (_, fx) = update(&s, Event::Chose(Action::Stop));
        assert!(fx.is_empty());
    }

    #[test]
    fn every_mutation_asks_for_a_fresh_poll_when_it_finishes() {
        let mutations = || {
            [
                Mutation::Command(C::Start),
                Mutation::Command(C::Stop),
                Mutation::Command(C::Restart),
                Mutation::Command(C::Reload),
                Mutation::SavePassword(password()),
                Mutation::ApplyConfig(edits()),
                Mutation::EnableRelay,
            ]
        };
        for mutation in mutations() {
            let kind = mutation.kind();
            let (s, fx) = ask(&running(), A, mutation);
            assert_eq!(s.in_flight, Some(InFlight { target: A, kind }));
            assert!(matches!(&fx[..], [Effect::Mutate { target: A, .. }]));
            let (s, fx) = done(&s, Some("failed"));
            assert_eq!(fx, [Effect::Poll(Revision(1))], "{kind:?}");
            assert_eq!((s.in_flight, s.observed()), (None, None), "{kind:?}");
            assert_eq!(s.last_error.as_deref(), Some("failed"));
            let (s, _) = update(&s, fresh(&s, Status::Running));
            assert_eq!(s.observed(), Some(Status::Running));
        }
    }

    /// Only the mutation holding the slot releases it.
    #[test]
    fn a_completion_that_does_not_own_the_slot_is_ignored() {
        let (s, _) = update(&running(), Event::Chose(Action::Restart));
        for (target, kind) in [(A, MutationKind::Reload), (B, MutationKind::Restart)] {
            let event = Event::Mutated {
                target,
                kind,
                error: None,
            };
            let (next, fx) = update(&s, event);
            assert_eq!((next, fx), (s.clone(), vec![]));
        }
    }

    #[test]
    fn quit_while_busy_waits_for_the_command_and_a_fresh_poll_before_stopping() {
        let (s, _) = update(&running(), Event::Chose(Action::Restart));
        let (s, fx) = update(&s, Event::Chose(Action::Quit));
        assert!(fx.is_empty(), "no concurrent stop");
        let (s, fx) = done(&s, None);
        assert_eq!(fx, [Effect::Poll(Revision(1))]);
        let (s, fx) = update(&s, fresh(&s, Status::Running));
        assert_eq!(fx, [run(C::Stop)]);
        let (_, fx) = done(&s, None);
        assert_eq!(fx, [Effect::Exit]);
    }

    /// Bounded: the stop running when quitting begins is the one attempt, and its outcome,
    /// success or failure, ends the wait without a poll or a second stop.
    #[test]
    fn quit_while_stopping_exits_without_a_second_stop() {
        for error in [None, Some("boom")] {
            let (s, _) = update(&running(), Event::Chose(Action::Stop));
            let (s, fx) = update(&s, Event::Chose(Action::Quit));
            assert_eq!(fx, []);
            let (_, fx) = done(&s, error);
            assert_eq!(fx, [Effect::Exit], "{error:?}");
        }
    }

    #[test]
    fn apply_config_then_quit_waits_for_the_save_and_its_rollback() {
        let (s, fx) = ask(&running(), A, Mutation::ApplyConfig(edits()));
        assert_eq!(
            fx,
            [Effect::Mutate {
                target: A,
                mutation: Mutation::ApplyConfig(edits())
            }]
        );
        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(
            fx,
            [],
            "a stop now would race with the save or its rollback"
        );
        let (s, fx) = update(&s, Event::Chose(Action::Stop));
        assert_eq!(fx, [], "quitting owns the daemon");
        let (s, fx) = done(&s, Some("Nothing was saved: …"));
        assert_eq!(fx, [Effect::Poll(Revision(1))]);
        let (s, fx) = update(&s, fresh(&s, Status::Running));
        assert_eq!(fx, [run(C::Stop)]);
        assert_eq!(done(&s, None).1, [Effect::Exit]);
    }

    #[test]
    fn a_password_save_excludes_other_mutations_and_a_second_save() {
        let (s, fx) = ask(&running(), A, Mutation::SavePassword(password()));
        assert_eq!(fx.len(), 1);
        let saving = s.clone();
        let (s, fx) = update(&s, Event::Chose(Action::Restart));
        assert_eq!(fx, []);
        let (s, fx) = ask(&s, A, Mutation::Command(C::Restart));
        assert_eq!(fx, [], "the dialog's restart too");
        let (s, fx) = ask(&s, A, Mutation::SavePassword(password()));
        assert_eq!(fx, [], "a second submission");
        assert_eq!(s, saving);
        assert!(!s.accepts_mutation(A));

        let (s, _) = done(&s, None);
        assert!(s.accepts_mutation(A), "free again");
        let (_, fx) = ask(&s, A, Mutation::Command(C::Restart));
        assert_eq!(fx, [run(C::Restart)]);
    }

    #[test]
    fn enable_relay_then_quit_accounts_for_the_change() {
        let (s, _) = ask(&running(), A, Mutation::EnableRelay);
        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(fx, []);
        let (s, fx) = done(&s, None);
        assert_eq!(fx, [Effect::Poll(Revision(1))]);
        let (s, fx) = update(&s, fresh(&s, Status::Running));
        assert_eq!(fx, [run(C::Stop)]);
        assert_eq!(done(&s, None).1, [Effect::Exit]);

        // Without auto-stop the daemon needs nothing once the change is done.
        let keep = Settings {
            auto_stop_daemon: false,
            ..Settings::default()
        };
        let (s, _) = update(&state(keep), polled(Status::Running));
        let (s, _) = ask(&s, A, Mutation::EnableRelay);
        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(fx, []);
        let (_, fx) = done(&s, None);
        assert_eq!(fx, [Effect::Poll(Revision(1)), Effect::Exit]);
    }

    /// The `Stopped` seen before the start says nothing about the daemon after it.
    #[test]
    fn quit_after_a_start_waits_for_a_fresh_poll_before_deciding() {
        let (s, fx) = update(&state(Settings::default()), polled(Status::Stopped));
        assert_eq!(fx, [run(C::Start)]);
        let (s, _) = done(&s, None);
        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(fx, [], "must not exit on the obsolete Stopped");

        let (_, fx) = update(&s, fresh(&s, Status::Running));
        assert_eq!(fx, [run(C::Stop)]);
        let (_, fx) = update(&s, fresh(&s, Status::Stopped));
        assert_eq!(fx, [Effect::Exit], "the start failed: nothing to stop");
    }

    #[test]
    fn a_poll_begun_before_the_command_finished_does_not_count() {
        let (s, _) = update(&state(Settings::default()), polled(Status::Stopped));
        let begun_before = s.polls;
        let (s, _) = done(&s, None);
        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(fx, []);
        let (s, fx) = update(&s, polled_at(A, begun_before, Status::Stopped));
        assert_eq!(fx, [], "still waiting");
        assert_eq!(
            s.snapshot,
            Some(snapshot(Status::Stopped)),
            "kept for display"
        );
        assert_eq!(s.observed(), None, "but not used for decisions");
        let (_, fx) = update(&s, fresh(&s, Status::Running));
        assert_eq!(fx, [run(C::Stop)]);
    }

    /// The restart belongs to A: switching to B is refused while it runs, so its completion
    /// can only ever lead to a stop of A.
    #[test]
    fn a_target_switch_is_refused_while_a_command_runs() {
        let (s, _) = update(&running(), Event::Chose(Action::Restart));
        let (s, fx) = retarget(&s, "/elsewhere");
        assert_eq!(
            fx,
            [Effect::RefuseSettings(RETARGET_REFUSED)],
            "the dialog stays open; nothing persisted or reconfigured"
        );
        assert_eq!((s.target, s.settings.home.clone()), (A, None));

        let (s, _) = update(&s, Event::Terminate);
        let (s, fx) = done(&s, None);
        assert_eq!(fx, [Effect::Poll(Revision(1))]);
        let (s, fx) = update(&s, polled_at(B, s.polls, Status::Running));
        assert_eq!(fx, [], "no observation of B can exist, and none counts");
        let (_, fx) = update(&s, fresh(&s, Status::Running));
        assert_eq!(fx, [run_on(A, C::Stop)]);
    }

    #[test]
    fn a_target_switch_is_refused_while_quitting() {
        let keep = Settings {
            auto_stop_daemon: false,
            ..Settings::default()
        };
        let (s, _) = update(&state(keep), polled(Status::Running));
        let (s, _) = saved(&s, LaunchAtLogin::User);
        let (s, _) = update(&s, Event::Terminate);
        let (s, fx) = retarget(&s, "/elsewhere");
        assert_eq!(
            (s.target, fx),
            (A, vec![Effect::RefuseSettings(RETARGET_REFUSED)])
        );
    }

    /// A save on a stopped daemon goes to `config.json` only; it is not taken for a start.
    #[test]
    fn quit_after_an_offline_save_stops_nothing_it_does_not_see_running() {
        let stopped = Settings {
            auto_start_daemon: false,
            ..Settings::default()
        };
        let (s, _) = update(&state(stopped), polled(Status::Stopped));
        for (mutation, seen) in [
            (Mutation::SavePassword(password()), Status::Stopped),
            (Mutation::ApplyConfig(edits()), Status::Stopped),
            (Mutation::SavePassword(password()), Status::Unavailable),
            (Mutation::ApplyConfig(edits()), Status::Unavailable),
        ] {
            let (s, _) = ask(&s, A, mutation);
            let (s, fx) = update(&s, Event::Terminate);
            assert_eq!(fx, []);
            let (s, fx) = done(&s, None);
            assert_eq!(fx, [Effect::Poll(Revision(1))], "decided on a fresh look");
            let (_, fx) = update(&s, fresh(&s, seen));
            assert_eq!(fx, [Effect::Exit], "{seen:?}: no stop");
        }
    }

    /// A poller that dies leaves nothing to wait for: the daemon becomes unavailable and a
    /// quit waiting for the observation after a mutation goes on.
    #[test]
    fn a_lost_poller_cannot_hang_quitting() {
        let (s, _) = ask(&running(), A, Mutation::SavePassword(password()));
        let (s, _) = update(&s, Event::Terminate);
        let (s, fx) = done(&s, None);
        assert_eq!(fx, [Effect::Poll(Revision(1))]);
        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(fx, [], "quitting again changes nothing");

        let (s, fx) = update(&s, Event::PollerStopped("the poller stopped".into()));
        assert_eq!(fx, [Effect::Exit], "unavailable is not known to be up");
        assert_eq!(
            s.snapshot,
            Some(Snapshot::Unavailable("the poller stopped".into()))
        );

        // Lost before the first poll, it settles the start-up check the same way.
        let (s, fx) = update(
            &state(Settings::default()),
            Event::PollerStopped("gone".into()),
        );
        assert_eq!((s.observed(), fx), (Some(Status::Unavailable), vec![]));
    }

    #[test]
    fn a_dialog_opens_files_only_of_its_own_target() {
        let open = |target| Event::OpenExternal {
            target,
            external: External::DaemonConfig,
        };
        let (s, fx) = update(&running(), open(A));
        assert_eq!(fx, [Effect::OpenExternal(External::DaemonConfig)]);
        let (s, _) = retarget(&s, "/elsewhere");
        let (s, fx) = update(&s, open(A));
        assert_eq!(fx, [], "queued behind the switch: A's config is not B's");
        assert_eq!(
            update(&s, open(B)).1,
            [Effect::OpenExternal(External::DaemonConfig)]
        );
    }

    /// Switching while idle drops what was known of A: its observation, its pending poll and
    /// its error. Whatever A's dialogs still send is then dropped.
    #[test]
    fn requests_from_a_previous_target_are_rejected() {
        let (s, _) = update(&running(), Event::Chose(Action::Reload));
        let (s, _) = done(&s, Some("reload failed"));
        let (s, fx) = retarget(&s, "/elsewhere");
        assert!(fx.contains(&Effect::Reconfigure(s.settings.clone(), B)));
        assert_eq!(s.target, B);
        assert_eq!((&s.snapshot, s.activity()), (&None, None));
        assert_eq!(s.last_error, None);

        let (s, fx) = ask(&s, A, Mutation::Command(C::Restart));
        assert_eq!((s.in_flight, fx), (None, vec![]));
        let (s, fx) = ask(&s, A, Mutation::SavePassword(password()));
        assert_eq!((s.in_flight, fx), (None, vec![]));
        let (s, _) = update(&s, polled_at(A, s.polls, Status::Running));
        assert_eq!(s.snapshot, None, "A's polls are dropped too");

        let (s, fx) = ask(&s, B, Mutation::Command(C::Restart));
        assert_eq!(fx, [run_on(B, C::Restart)]);
        assert_eq!(
            s.in_flight,
            Some(InFlight {
                target: B,
                kind: MutationKind::Restart
            })
        );
    }

    /// The dialog that asked may be closed or replaced by the time the worker is done: the
    /// completion alone releases the slot and carries a pending quit on.
    #[test]
    fn a_completion_releases_the_slot_without_its_dialog() {
        let (s, _) = ask(&running(), A, Mutation::SavePassword(password()));
        // The dialog closes here; nothing reaches `update` for that.
        let (free, _) = done(&s, None);
        assert!(free.accepts_mutation(A));

        let (s, fx) = update(&s, Event::Terminate);
        assert_eq!(fx, []);
        let (s, _) = done(&s, Some("cannot write config.json"));
        let (s, fx) = update(&s, fresh(&s, Status::Running));
        assert_eq!(fx, [run(C::Stop)]);
        assert_eq!(done(&s, None).1, [Effect::Exit]);
    }

    #[test]
    fn failures_surface_in_the_menu() {
        let (s, _) = update(&state(Settings::default()), Event::Failed("nope".into()));
        assert_eq!(s.last_error.as_deref(), Some("nope"));
    }
}
