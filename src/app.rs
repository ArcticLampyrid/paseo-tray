//! Wires the pure state machine to Slint: owns the tray, dialogs and poller,
//! and runs the effects `state::update` asks for. All of it lives on the UI
//! thread; other threads reach it only through `send`.

use crate::{
    actions::{self, Dialog},
    autostart,
    cli::Cli,
    config,
    daemon::{self, Observer, Snapshot},
    daemon_config,
    dialogs::{self, Bound, DaemonWindow, PairWindow, PasswordWindow},
    icon::{self, Tone},
    password,
    state::{update, AppState, Effect, Event, Mutation, MutationKind, Revision, TargetId},
    view::{self, View},
    watch::Watcher,
    SettingsDialog, Tray,
};
use anyhow::{Context, Result};
use slint::{ComponentHandle, Image};
use std::{
    cell::RefCell,
    collections::HashMap,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::Duration,
};

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Delivers an event to the app from any thread. Fails once the event loop has ended.
pub fn send(event: Event) -> Result<(), slint::EventLoopError> {
    slint::invoke_from_event_loop(move || {
        APP.with_borrow_mut(|app| {
            if let Some(app) = app {
                app.handle(event);
            }
        })
    })
}

enum PollMsg {
    /// The watcher saw a change.
    Wake,
    /// `update` asks for an observation that begins after this request.
    Fresh(Revision),
    /// A new target: the settings' CLI and home (or why they name none) and interval.
    Reconfigure(Result<Cli, String>, Duration, TargetId),
}

/// Dialog windows must stay alive while open; opening a dialog again replaces it.
#[derive(Default)]
struct Dialogs {
    password: Option<PasswordWindow>,
    pair: Option<PairWindow>,
    daemon: Option<DaemonWindow>,
    settings: Option<SettingsDialog>,
}

impl Dialogs {
    fn sync(&mut self, state: &AppState) {
        sync(&mut self.password, state);
        sync(&mut self.pair, state);
        sync(&mut self.daemon, state);
    }
}

/// A dialog of a previous target closes: what it would send concerns another daemon. The
/// one left shows the mutation slot as it is now.
fn sync<D: Bound>(slot: &mut Option<D>, state: &AppState) {
    if let Some(stale) = slot.take_if(|d| d.target() != state.target) {
        stale.close();
    }
    if let Some(dialog) = slot {
        dialog.render(view::dialog(state, dialog.target(), D::KIND));
    }
}

fn replace<D: Bound>(slot: &mut Option<D>, dialog: D) {
    if let Some(old) = slot.replace(dialog) {
        old.close();
    }
}

/// The dialog of `target` in `slot`, if one is open there.
fn bound<D: Bound>(slot: &Option<D>, target: TargetId) -> Option<&D> {
    slot.as_ref().filter(|d| d.target() == target)
}

struct App {
    state: AppState,
    /// The paseo program and daemon home for `state.target`, or why the settings name none.
    cli: Result<Cli, String>,
    tray: Tray,
    /// What the tray currently shows, so only changed properties are converted and set.
    rendered: Option<View>,
    icons: HashMap<Tone, Image>,
    poller: Sender<PollMsg>,
    dialogs: Dialogs,
}

pub fn run() -> Result<()> {
    let settings = config::load();
    let cli = Cli::new(&settings)?;
    // Unreadable, it is unknown rather than off: whatever Settings saves is registered.
    let launch_at_login = autostart::current()
        .inspect_err(|e| eprintln!("paseo-tray: cannot read launch at login: {e:#}"))
        .ok();
    let state = AppState::new(settings, launch_at_login);

    let tray = Tray::new()?;
    tray.on_choose(|id| {
        if let Some(action) = actions::Action::from_id(&id) {
            let _ = send(Event::Chose(action));
        }
    });
    tray.on_tray_clicked(|| {
        let _ = send(Event::TrayClicked);
    });
    let poller = spawn_poller(cli.clone(), state.settings.poll_interval(), state.target);

    let mut app = App {
        state,
        cli: Ok(cli),
        tray,
        rendered: None,
        icons: HashMap::new(),
        poller,
        dialogs: Dialogs::default(),
    };
    app.render();
    app.tray.show()?;
    APP.set(Some(app));

    // SIGINT/SIGTERM follow the same shutdown path as the Quit item.
    if let Err(e) = ctrlc::set_handler(|| {
        let _ = send(Event::Terminate);
    }) {
        eprintln!("paseo-tray: cannot install signal handler: {e}");
    }
    // Logoff and shutdown follow it too. Dropped once the event loop is done, which lets a
    // waiting session end go on.
    #[cfg(windows)]
    let _session = crate::session::SessionEnd::spawn(|| {
        let _ = send(Event::Terminate);
    })
    .inspect_err(|e| eprintln!("paseo-tray: cannot watch for logoff and shutdown: {e}"))
    .ok();

    slint::run_event_loop_until_quit()?;
    APP.set(None); // removes the tray icon
    Ok(())
}

impl App {
    fn handle(&mut self, event: Event) {
        let (next, effects) = update(&self.state, event);
        self.state = next;
        for effect in effects {
            self.run(effect);
        }
        self.render();
    }

    fn run(&mut self, effect: Effect) {
        match effect {
            Effect::Mutate { target, mutation } => self.mutate(target, mutation),
            Effect::OpenExternal(external) => {
                let cli = self.cli();
                let snapshot = self.state.snapshot.clone();
                thread::spawn(move || {
                    if let Err(e) = cli.and_then(|cli| external.open(&cli, snapshot.as_ref())) {
                        fail(format!("{e:#}"));
                    }
                });
            }
            Effect::Open(dialog) => {
                if let Err(e) = self.open(dialog) {
                    fail(format!("cannot open {dialog:?} dialog: {e:#}"));
                }
            }
            Effect::Poll(revision) => self.tell_poller(PollMsg::Fresh(revision)),
            Effect::Reconfigure(settings, target) => {
                let cli = Cli::new(&settings).map_err(|e| format!("cannot apply settings: {e:#}"));
                if let Err(e) = &cli {
                    fail(e.clone());
                }
                self.cli = cli.clone();
                self.tell_poller(PollMsg::Reconfigure(cli, settings.poll_interval(), target));
            }
            Effect::Persist(settings) => {
                if let Err(e) = config::save(&settings) {
                    fail(format!("cannot save settings: {e:#}"));
                }
            }
            Effect::CloseSettings => {
                if let Some(dialog) = self.dialogs.settings.take() {
                    let _ = dialog.hide();
                }
            }
            Effect::RefuseSettings(reason) => match &self.dialogs.settings {
                Some(dialog) if dialog.window().is_visible() => dialog.set_message(reason.into()),
                _ => fail(reason.into()),
            },
            Effect::SetLaunchAtLogin(mode) => {
                thread::spawn(move || {
                    let changed = autostart::set(mode);
                    let registered = autostart::current();
                    // The change's own failure says more than the readback's.
                    match (changed, &registered) {
                        (Err(e), _) => fail(format!("cannot change launch at login: {e:#}")),
                        (Ok(()), Err(e)) => fail(format!("cannot read launch at login: {e:#}")),
                        (Ok(()), Ok(_)) => {}
                    }
                    let _ = send(Event::LaunchAtLoginChanged(registered.ok()));
                });
            }
            Effect::Exit => {
                let _ = self.tray.hide();
                let _ = slint::quit_event_loop();
            }
        }
    }

    /// Once the poller is gone, nothing it would observe can come: `update` hears so
    /// rather than wait for it.
    fn tell_poller(&self, msg: PollMsg) {
        if self.poller.send(msg).is_err() {
            let _ = send(Event::PollerStopped(POLLER_STOPPED.into()));
        }
    }

    fn cli(&self) -> Result<Cli> {
        self.cli.clone().map_err(anyhow::Error::msg)
    }

    /// Runs a mutation on a worker. The dialog of its target, if one is still open, shows
    /// the outcome; the completion goes to `update` regardless, after it, so the dialog
    /// shows the outcome before the slot is released.
    fn mutate(&self, target: TargetId, mutation: Mutation) {
        let completion = Completion(Some((target, mutation.kind())));
        let cli = match &self.cli {
            Ok(cli) => cli.clone(),
            Err(e) => return completion.report(Some(e.clone())),
        };
        let describe = |e: &anyhow::Error| format!("{e:#}");
        match mutation {
            Mutation::Command(command) => {
                thread::spawn(move || {
                    completion.report(command.run(&cli).as_ref().err().map(describe))
                });
            }
            Mutation::SavePassword(password) => {
                let present = bound(&self.dialogs.password, target).map(PasswordWindow::presenter);
                thread::spawn(move || {
                    let result = password::save(&cli, &password);
                    let error = result.as_ref().err().map(describe);
                    if let Some(present) = present {
                        present(result);
                    }
                    completion.report(error);
                });
            }
            Mutation::ApplyConfig(edits) => {
                let present = bound(&self.dialogs.daemon, target).map(DaemonWindow::presenter);
                thread::spawn(move || {
                    let result = daemon_config::apply(&cli, &edits);
                    let error = result.as_ref().err().map(daemon_config::Failed::message);
                    if let Some(present) = present {
                        present(result);
                    }
                    completion.report(error);
                });
            }
            Mutation::EnableRelay => {
                let present = bound(&self.dialogs.pair, target).map(PairWindow::presenter);
                thread::spawn(move || {
                    let fetched = dialogs::fetch_offer(&cli, true);
                    let error = fetched.as_ref().err().map(describe);
                    if let Some(present) = present {
                        present(fetched);
                    }
                    completion.report(error);
                });
            }
        }
    }

    fn open(&mut self, dialog: Dialog) -> Result<()> {
        let target = self.state.target;
        match dialog {
            Dialog::Password => replace(&mut self.dialogs.password, PasswordWindow::open(target)?),
            Dialog::Daemon { enable_web_ui } => {
                (self.state.snapshot.as_ref())
                    .and_then(daemon::Snapshot::known)
                    .context("the daemon's configuration is not available")?;
                let window = DaemonWindow::open(self.cli()?, target, enable_web_ui)?;
                replace(&mut self.dialogs.daemon, window);
            }
            Dialog::Pair => {
                let window = PairWindow::open(self.cli()?, target)?;
                replace(&mut self.dialogs.pair, window);
            }
            Dialog::Settings => {
                let settings = dialogs::open_settings(
                    &self.state.settings,
                    self.state.desired_launch_at_login(),
                )?;
                if let Some(old) = self.dialogs.settings.replace(settings) {
                    let _ = old.hide();
                }
            }
        }
        Ok(())
    }

    fn render(&mut self) {
        let new = view::view(&self.state);
        let old = self.rendered.as_ref();
        let tray = &self.tray;
        macro_rules! sync {
            ($($field:ident => $setter:ident),* $(,)?) => {$(
                if old.is_none_or(|old| old.$field != new.$field) {
                    tray.$setter(new.$field.clone().into());
                }
            )*};
        }
        sync!(
            status_line => set_status_line,
            address_line => set_address_line,
            relay_line => set_relay_line,
            error_line => set_error_line,
            daemon_up => set_daemon_up,
            can_control => set_can_control,
            live => set_live,
            web_ui => set_web_ui,
            web_ui_open => set_web_ui_open,
            daemon_known => set_daemon_known,
            quit_stops_daemon => set_quit_stops_daemon,
            tooltip => set_status_tooltip,
        );
        if old.is_none_or(|old| old.tone != new.tone) {
            let icon = self
                .icons
                .entry(new.tone)
                .or_insert_with(|| icon::render(new.tone));
            tray.set_status_icon(icon.clone());
        }
        self.rendered = Some(new);
        self.dialogs.sync(&self.state);
    }
}

/// Reports a mutation's completion exactly once: when its worker reports it, or, should
/// the worker panic first, when dropped, so the slot (and a quit waiting on it) is never
/// held forever.
struct Completion(Option<(TargetId, MutationKind)>);

impl Completion {
    fn report(mut self, error: Option<String>) {
        if let Some((target, kind)) = self.0.take() {
            let _ = send(Event::Mutated {
                target,
                kind,
                error,
            });
        }
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        if let Some((target, kind)) = self.0.take() {
            let error = Some(format!("{kind:?} stopped before reporting its outcome"));
            let _ = send(Event::Mutated {
                target,
                kind,
                error,
            });
        }
    }
}

/// Reports a background failure in the menu (and on stderr).
fn fail(message: String) {
    eprintln!("paseo-tray: {message}");
    let _ = send(Event::Failed(message));
}

/// Polls on an interval and whenever the watcher sees the daemon's files change.
/// `PollMsg::Fresh` polls immediately; `Reconfigure` swaps the target and interval.
/// Each observation is tagged with the target and the newest revision received before it
/// began.
fn spawn_poller(cli: Cli, mut interval: Duration, mut target: TargetId) -> Sender<PollMsg> {
    let (tx, rx) = mpsc::channel();
    let wake = tx.clone();
    thread::spawn(move || {
        let inbox = Inbox(Some(rx));
        let rx = inbox.receiver();
        // Settings that name no daemon make every observation unavailable, for that reason.
        let mut subject: Result<Watched, String> = Ok(Watched::new(cli));
        let mut revision = Revision::default();
        loop {
            let snapshot = match &mut subject {
                Ok(watched) => watched.observe(&wake),
                Err(reason) => Snapshot::Unavailable(reason.clone()),
            };
            if send(Event::Polled {
                target,
                revision,
                snapshot,
            })
            .is_err()
            {
                break;
            }
            // Coalesce queued requests so a burst causes one extra poll, not many.
            let first = rx.recv_timeout(interval);
            for msg in first.into_iter().chain(rx.try_iter()) {
                match msg {
                    PollMsg::Wake => {}
                    PollMsg::Fresh(asked) => revision = revision.max(asked),
                    PollMsg::Reconfigure(cli, new_interval, new_target) => {
                        (subject, interval, target) =
                            (cli.map(Watched::new), new_interval, new_target);
                    }
                }
            }
        }
    });
    tx
}

const POLLER_STOPPED: &str = "the status poller stopped; restart the tray to observe the daemon";

/// The poller's end of its channel. Dropped as the poller's thread ends, by a panic too, it
/// closes the channel first, so any later request fails at `tell_poller`, then reports the
/// end itself for a request already queued.
struct Inbox(Option<Receiver<PollMsg>>);

impl Inbox {
    fn receiver(&self) -> &Receiver<PollMsg> {
        self.0.as_ref().expect("open until dropped")
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        drop(self.0.take());
        let _ = send(Event::PollerStopped(POLLER_STOPPED.into()));
    }
}

/// A home's daemon, observed through one `Observer` (and so one connection) for as long
/// as the target lasts.
struct Watched {
    cli: Cli,
    observer: Observer,
    watcher: Option<Watcher>,
}

impl Watched {
    fn new(cli: Cli) -> Watched {
        Watched {
            observer: Observer::new(cli.clone()),
            cli,
            watcher: None,
        }
    }

    fn observe(&mut self, wake: &Sender<PollMsg>) -> Snapshot {
        // The home may not exist yet, or may have been removed: until it can be watched,
        // the interval alone drives polling.
        if !self.watcher.as_ref().is_some_and(Watcher::is_running) {
            let wake = wake.clone();
            self.watcher =
                Watcher::spawn(self.cli.home(), move || wake.send(PollMsg::Wake).is_ok()).ok();
        }
        self.observer.observe()
    }
}
