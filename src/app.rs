//! Wires the pure state machine to Slint: owns the tray, dialogs and poller,
//! and runs the effects `state::update` asks for. All of it lives on the UI
//! thread; other threads reach it only through `send`.

use crate::{
    actions::{self, Dialog},
    autostart,
    cli::Cli,
    config,
    daemon::{self, Observer},
    dialogs,
    icon::{self, Tone},
    state::{update, AppState, Effect, Event},
    view::{self, View},
    watch::Watcher,
    DaemonDialog, PairDialog, PasswordDialog, SettingsDialog, Tray,
};
use anyhow::{Context, Result};
use slint::Image;
use std::{
    cell::RefCell,
    collections::HashMap,
    sync::mpsc::{self, Sender},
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
    Now,
    Reconfigure(Cli, Duration, u64),
}

/// Dialog windows must stay alive while open; opening a dialog again replaces it.
#[derive(Default)]
struct Dialogs {
    password: Option<PasswordDialog>,
    pair: Option<PairDialog>,
    daemon: Option<DaemonDialog>,
    settings: Option<SettingsDialog>,
}

struct App {
    state: AppState,
    /// The paseo program and daemon home for the current settings.
    cli: Cli,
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
    let poller = spawn_poller(
        cli.clone(),
        state.settings.poll_interval(),
        state.generation,
    );

    let mut app = App {
        state,
        cli,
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
            Effect::Spawn(action) => {
                let cli = self.cli.clone();
                let snapshot = self.state.snapshot.clone();
                thread::spawn(move || {
                    let error = actions::execute(action, &cli, snapshot.as_ref())
                        .err()
                        .map(|e| format!("{e:#}"));
                    let _ = send(Event::Finished { action, error });
                });
            }
            Effect::Open(dialog) => {
                if let Err(e) = self.open(dialog) {
                    fail(format!("cannot open {dialog:?} dialog: {e:#}"));
                }
            }
            Effect::Poll => {
                let _ = self.poller.send(PollMsg::Now);
            }
            Effect::Reconfigure(settings, generation) => match Cli::new(&settings) {
                Ok(cli) => {
                    self.cli = cli.clone();
                    let interval = settings.poll_interval();
                    let _ = self
                        .poller
                        .send(PollMsg::Reconfigure(cli, interval, generation));
                }
                Err(e) => fail(format!("cannot apply settings: {e:#}")),
            },
            Effect::Persist(settings) => {
                if let Err(e) = config::save(&settings) {
                    fail(format!("cannot save settings: {e:#}"));
                }
            }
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

    fn open(&mut self, dialog: Dialog) -> Result<()> {
        let cli = self.cli.clone();
        let running = self.state.observed() == Some(daemon::Status::Running);
        match dialog {
            Dialog::Password => {
                let home = cli.home().to_path_buf();
                self.dialogs.password = Some(dialogs::open_password(home, running)?);
            }
            Dialog::Daemon { enable_web_ui } => {
                (self.state.snapshot.as_ref())
                    .and_then(daemon::Snapshot::known)
                    .context("the daemon's configuration is not available")?;
                self.dialogs.daemon = Some(dialogs::open_daemon(cli, enable_web_ui, running)?);
            }
            Dialog::Pair => self.dialogs.pair = Some(dialogs::open_pair(cli)?),
            Dialog::Settings => {
                let settings = dialogs::open_settings(
                    &self.state.settings,
                    self.state.desired_launch_at_login(),
                )?;
                self.dialogs.settings = Some(settings);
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
    }
}

/// Reports a background failure in the menu (and on stderr).
fn fail(message: String) {
    eprintln!("paseo-tray: {message}");
    let _ = send(Event::Failed(message));
}

/// Polls on an interval and whenever the watcher sees the daemon's files change.
/// `PollMsg::Now` polls immediately; `Reconfigure` swaps the target, interval and the
/// generation that tags each poll.
fn spawn_poller(mut cli: Cli, mut interval: Duration, mut generation: u64) -> Sender<PollMsg> {
    let (tx, rx) = mpsc::channel();
    let wake = tx.clone();
    thread::spawn(move || {
        let mut observer = Observer::new(cli.clone());
        let mut watcher: Option<Watcher> = None;
        loop {
            // The home may not exist yet, or may have been removed: until it can be watched,
            // the interval alone drives polling.
            if !watcher.as_ref().is_some_and(Watcher::is_running) {
                let wake = wake.clone();
                watcher = Watcher::spawn(cli.home(), move || wake.send(PollMsg::Now).is_ok()).ok();
            }
            let snapshot = observer.observe();
            if send(Event::Polled {
                snapshot,
                generation,
            })
            .is_err()
            {
                break;
            }
            // Coalesce queued requests so a burst causes one extra poll, not many.
            let first = rx.recv_timeout(interval);
            for msg in first.into_iter().chain(rx.try_iter()) {
                if let PollMsg::Reconfigure(new_cli, new_interval, new_generation) = msg {
                    (cli, interval, generation) = (new_cli, new_interval, new_generation);
                    observer = Observer::new(cli.clone());
                    watcher = None;
                }
            }
        }
    });
    tx
}
