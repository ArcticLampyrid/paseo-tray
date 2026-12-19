//! Observing the daemon: one `Snapshot` per poll, read from paseo's own files and local RPC
//! without running the CLI. Mirrors what `paseo daemon status` reports (upstream
//! `packages/cli/src/commands/daemon/status.ts`): the lifecycle comes from the instance
//! lock, the live relay state from `daemon.get_status`, asked over the owner endpoint where
//! the daemon publishes one and over its listener otherwise.

use crate::{
    cli::Cli,
    home::{Config, Credential, Lock},
    rpc::{self, Endpoint, Route},
};
use anyhow::{ensure, Result};

/// What the tray shows. A `Snapshot` only yields `Running`, `Starting`, `Stopped` and
/// `Unavailable`; the transitional ones are overlaid by `state::AppState` while a command runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Checking,
    Running,
    Starting,
    Stopping,
    Restarting,
    Reloading,
    Stopped,
    Unavailable,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Checking => "checking…",
            Status::Running => "running",
            Status::Starting => "starting…",
            Status::Stopping => "stopping…",
            Status::Restarting => "restarting…",
            Status::Reloading => "reloading…",
            Status::Stopped => "stopped",
            Status::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Snapshot {
    /// The daemon could not be observed, for this reason. Never read as "stopped".
    Unavailable(String),
    Known(Daemon),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Daemon {
    pub config: Config,
    pub state: State,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Stopped,
    /// The supervisor holds the lock but has not bound its listener yet.
    Starting,
    Running {
        /// The advertised listener (the lock's `listen`), never the owner endpoint: it is
        /// what the daemon serves, the WebUI included.
        endpoint: Endpoint,
        relay_enabled: bool,
    },
}

impl Snapshot {
    pub fn status(&self) -> Status {
        match self {
            Snapshot::Unavailable(_) => Status::Unavailable,
            Snapshot::Known(daemon) => match daemon.state {
                State::Stopped => Status::Stopped,
                State::Starting => Status::Starting,
                State::Running { .. } => Status::Running,
            },
        }
    }

    pub fn known(&self) -> Option<&Daemon> {
        match self {
            Snapshot::Known(daemon) => Some(daemon),
            Snapshot::Unavailable(_) => None,
        }
    }
}

impl Daemon {
    /// The live relay state while running, else what the config will apply.
    pub fn relay_enabled(&self) -> bool {
        match self.state {
            State::Running { relay_enabled, .. } => relay_enabled,
            _ => self.config.relay_enabled,
        }
    }

    /// Only while running with the WebUI enabled, on a TCP address.
    pub fn web_ui_url(&self) -> Option<String> {
        match &self.state {
            State::Running { endpoint, .. } if self.config.web_ui_enabled => endpoint.http_url(),
            _ => None,
        }
    }
}

/// Observes one daemon home, keeping a connection to its running instance between polls.
pub struct Observer {
    cli: Cli,
    cli_installed: bool,
    connection: Option<(Lock, rpc::Connection)>,
}

impl Observer {
    pub fn new(cli: Cli) -> Self {
        Self {
            cli,
            cli_installed: false,
            connection: None,
        }
    }

    pub fn observe(&mut self) -> Snapshot {
        self.read().map_or_else(
            |e| {
                self.connection = None;
                Snapshot::Unavailable(format!("{e:#}"))
            },
            Snapshot::Known,
        )
    }

    fn read(&mut self) -> Result<Daemon> {
        // Without the CLI the tray cannot control the daemon, so it must not offer to.
        // Checked until found, then trusted for this target.
        if !self.cli_installed {
            self.cli.ensure_installed()?;
            self.cli_installed = true;
        }
        let config = Config::read(self.cli.home())?;
        let state = self.state()?;
        if !matches!(state, State::Running { .. }) {
            self.connection = None;
        }
        Ok(Daemon { config, state })
    }

    fn state(&mut self) -> Result<State> {
        let Some(lock) = Lock::read_live(self.cli.home())? else {
            return Ok(State::Stopped);
        };
        let Some(endpoint) = lock.listen.clone() else {
            return Ok(State::Starting);
        };
        let status = self.status(&lock, &endpoint)?;
        // The answer only describes the lock it was asked through if that lock still
        // stands (upstream `status.ts`, `DAEMON_REPLACED`). Comparing the supervisor's pid
        // with the one in the answer would not do: that is the worker's.
        ensure!(
            Lock::read_live(self.cli.home())?.as_ref() == Some(&lock),
            "the daemon changed while its status was read"
        );
        Ok(State::Running {
            relay_enabled: status.relay_enabled,
            endpoint,
        })
    }

    /// Asks the instance holding `lock`, reusing the connection to it if there is one. The
    /// lock names the owner endpoint too, so a connection never outlives a change of route.
    fn status(&mut self, lock: &Lock, endpoint: &Endpoint) -> Result<rpc::DaemonStatus> {
        let reused = self.connection.take().filter(|(owner, _)| owner == lock);
        if let Some((owner, mut connection)) = reused {
            // The daemon may have closed an idle connection, or a restarted worker taken
            // over the same socket path; then connect afresh, once.
            if let Ok(status) = connection.status() {
                self.connection = Some((owner, connection));
                return Ok(status);
            }
        }
        let credential;
        let route = match &lock.owner_endpoint {
            Some(owner) => Route::Owner(owner),
            // Read only for this route: a stale credential cannot break the owner's.
            None => {
                credential = Credential::read(self.cli.home())?;
                Route::Legacy(endpoint, credential.as_ref())
            }
        };
        let mut connection = rpc::Connection::open(route)?;
        let status = connection.status()?;
        self.connection = Some((lock.clone(), connection));
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Settings,
        home::tests::{write_lock, write_lock_with},
        rpc::mock,
    };
    use serde_json::json;
    use std::{fs, path::Path};

    fn observer(home: &Path) -> Observer {
        Observer::new(
            Cli::new(&Settings {
                // Any executable will do; nothing here runs it.
                cli_path: Some(std::env::current_exe().unwrap()),
                home: Some(home.into()),
                ..Settings::default()
            })
            .unwrap(),
        )
    }

    #[test]
    fn lifecycle_follows_the_lock_and_relay_the_live_daemon() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let mut observer = observer(home);
        let state = |snapshot: Snapshot| snapshot.known().unwrap().state.clone();
        assert_eq!(state(observer.observe()), State::Stopped);

        write_lock(home, None);
        assert_eq!(state(observer.observe()), State::Starting);

        let daemon = mock::spawn(mock::Behaviour::new(
            json!({ "daemonStatusRpc": true }),
            json!({ "enabled": true }),
        ));
        write_lock(home, Some(&daemon.listen));
        for _ in 0..3 {
            assert_eq!(
                state(observer.observe()),
                State::Running {
                    endpoint: Endpoint::parse(&daemon.listen).unwrap(),
                    relay_enabled: true
                }
            );
        }
        assert_eq!(daemon.connections(), 1, "kept open");

        fs::remove_file(home.join(crate::home::LOCK)).unwrap();
        assert_eq!(state(observer.observe()), State::Stopped);
        assert!(observer.connection.is_none(), "closed once stopped");
    }

    #[test]
    fn anything_unreadable_is_unavailable_never_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::write(home.join(crate::home::CONFIG), "{ broken").unwrap();
        assert!(
            matches!(observer(home).observe(), Snapshot::Unavailable(e) if e.contains("invalid config"))
        );

        fs::remove_file(home.join(crate::home::CONFIG)).unwrap();
        write_lock(home, Some("127.0.0.1:1"));
        assert!(
            matches!(observer(home).observe(), Snapshot::Unavailable(e) if e.contains("cannot reach"))
        );

        let daemon = mock::spawn(mock::Behaviour::new(json!({}), json!(null)));
        write_lock(home, Some(&daemon.listen));
        assert!(
            matches!(observer(home).observe(), Snapshot::Unavailable(e) if e.contains("status RPC"))
        );

        let missing_cli = Cli::new(&Settings {
            cli_path: Some("/nonexistent/paseo".into()),
            home: Some(home.into()),
            ..Settings::default()
        })
        .unwrap();
        assert!(
            matches!(Observer::new(missing_cli).observe(), Snapshot::Unavailable(e) if e.contains("not found"))
        );
    }

    /// A password-protected v0.22.0 listener: it admits no local client.
    #[cfg(unix)]
    fn protected_listener() -> mock::Daemon {
        mock::spawn(mock::Behaviour {
            reject: Some("password_required"),
            ..mock::Behaviour::daemon()
        })
    }

    fn state(snapshot: Snapshot) -> State {
        match snapshot {
            Snapshot::Known(daemon) => daemon.state,
            Snapshot::Unavailable(e) => panic!("unavailable: {e}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn asks_over_the_owner_endpoint_but_shows_the_listener() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let listener = protected_listener();
        let owner = mock::spawn_unix(
            &home.join("owner.sock"),
            mock::Behaviour::new(
                json!({ "daemonStatusRpc": true }),
                json!({ "enabled": true }),
            ),
        );
        fs::write(
            home.join(crate::home::CONFIG),
            r#"{"features":{"webUi":{"enabled":true}}}"#,
        )
        .unwrap();
        // Stale and malformed: it must not even be read.
        fs::write(home.join(crate::home::CREDENTIAL), "stale").unwrap();
        let fields = json!({ "serverId": "srv_test", "ownerEndpoint": owner.listen });
        write_lock_with(home, Some(&listener.listen), fields);
        let snapshot = observer(home).observe();
        assert_eq!(
            state(snapshot.clone()),
            State::Running {
                endpoint: Endpoint::parse(&listener.listen).unwrap(),
                relay_enabled: true,
            }
        );
        assert_eq!(
            snapshot.known().unwrap().web_ui_url(),
            Some(format!("http://{}", listener.listen)),
            "the WebUI is on the listener, not the owner socket"
        );
        assert_eq!(listener.connections(), 0);
        assert!(owner.hellos()[0].get("auth").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn an_unreachable_owner_endpoint_is_not_traded_for_the_listener() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let listener = mock::spawn(mock::Behaviour::daemon());
        let missing = home.join("missing.sock");
        let fields = json!({ "serverId": "srv_test", "ownerEndpoint": missing });
        write_lock_with(home, Some(&listener.listen), fields);
        let snapshot = observer(home).observe();
        assert!(
            matches!(&snapshot, Snapshot::Unavailable(e) if e.contains("owner endpoint")),
            "{snapshot:?}"
        );
        assert_eq!(listener.connections(), 0, "no fallback to the listener");
    }

    /// The in-place upgrade case: an old supervisor's lock, completed by the worker.
    #[cfg(unix)]
    #[test]
    fn asks_over_the_workers_published_owner_endpoint() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let listener = protected_listener();
        let owner = mock::spawn_unix(&home.join("owner.sock"), mock::Behaviour::daemon());
        write_lock_with(
            home,
            Some(&listener.listen),
            json!({ "serverId": "srv_test" }),
        );
        let mut observer = observer(home);
        let snapshot = observer.observe();
        assert!(
            matches!(&snapshot, Snapshot::Unavailable(e) if e.contains("stop and start")),
            "without the record the listener refuses: {snapshot:?}"
        );
        crate::home::tests::write_worker_record(home, &owner.listen, json!({}));
        assert!(matches!(state(observer.observe()), State::Running { .. }));
        assert_eq!((listener.connections(), owner.connections()), (1, 1));
    }

    /// Upstream uses a matching live worker's endpoint verbatim, so an empty one fails
    /// there too; it never means "use the listener".
    #[test]
    fn an_empty_owner_endpoint_from_the_worker_is_not_traded_for_the_listener() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let listener = mock::spawn(mock::Behaviour::daemon());
        write_lock_with(
            home,
            Some(&listener.listen),
            json!({ "serverId": "srv_test" }),
        );
        crate::home::tests::write_worker_record(home, "", json!({}));
        let snapshot = observer(home).observe();
        assert!(
            matches!(&snapshot, Snapshot::Unavailable(e) if e.contains("owner endpoint")),
            "{snapshot:?}"
        );
        assert_eq!(listener.connections(), 0, "no fallback to the listener");
    }

    #[test]
    fn the_legacy_route_presents_the_local_credential() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let token = "B".repeat(43);
        fs::write(home.join(crate::home::CREDENTIAL), &token).unwrap();
        let daemon = mock::spawn(mock::Behaviour::daemon());
        write_lock(home, Some(&daemon.listen));
        assert!(matches!(
            state(observer(home).observe()),
            State::Running { .. }
        ));
        assert_eq!(daemon.hellos()[0]["auth"]["token"], token);

        fs::write(home.join(crate::home::CREDENTIAL), "stale").unwrap();
        let snapshot = observer(home).observe();
        assert!(
            matches!(&snapshot, Snapshot::Unavailable(e) if e.contains("valid credential")),
            "{snapshot:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_owner_endpoint_is_a_new_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let first = mock::spawn_unix(&home.join("first.sock"), mock::Behaviour::daemon());
        let second = mock::spawn_unix(&home.join("second.sock"), mock::Behaviour::daemon());
        let started = crate::home::tests::now();
        let lock = |owner: &str| {
            let fields =
                json!({ "startedAt": started, "serverId": "srv_test", "ownerEndpoint": owner });
            write_lock_with(home, Some("127.0.0.1:1"), fields);
        };
        let mut observer = observer(home);
        lock(&first.listen);
        assert!(matches!(state(observer.observe()), State::Running { .. }));
        lock(&second.listen);
        assert!(matches!(state(observer.observe()), State::Running { .. }));
        assert_eq!((first.connections(), second.connections()), (1, 1));
    }

    /// A restarted worker may bind the same owner socket path under the same supervisor;
    /// the reused connection then fails and the tray reconnects, once.
    #[cfg(unix)]
    #[test]
    fn a_dropped_connection_is_reopened_once() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let owner = mock::spawn_unix(
            &home.join("owner.sock"),
            mock::Behaviour {
                close_after: Some(1),
                ..mock::Behaviour::daemon()
            },
        );
        let fields = json!({ "serverId": "srv_test", "ownerEndpoint": owner.listen });
        write_lock_with(home, Some("127.0.0.1:1"), fields);
        let mut observer = observer(home);
        for polls in 1..=3 {
            assert!(matches!(state(observer.observe()), State::Running { .. }));
            assert_eq!(owner.connections(), polls);
        }
    }

    /// Upstream `DAEMON_REPLACED`: an answer from an instance that no longer holds the lock
    /// describes nothing; the lock's change wakes the next poll.
    #[test]
    fn a_daemon_replaced_mid_status_is_not_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        // Armed with the listener to write a new lock for, once.
        let replace = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let daemon = mock::spawn(mock::Behaviour {
            on_status: Some(std::sync::Arc::new({
                let (home, replace) = (home.clone(), replace.clone());
                move || {
                    if let Some(listen) = replace.lock().unwrap().take() {
                        write_lock(&home, Some(&listen));
                    }
                }
            })),
            ..mock::Behaviour::daemon()
        });
        write_lock_with(
            &home,
            Some(&daemon.listen),
            json!({ "startedAt": "earlier" }),
        );
        let mut observer = observer(&home);
        assert!(matches!(state(observer.observe()), State::Running { .. }));
        *replace.lock().unwrap() = Some(daemon.listen.clone());
        let snapshot = observer.observe();
        assert!(
            matches!(&snapshot, Snapshot::Unavailable(e) if e.contains("changed while")),
            "{snapshot:?}"
        );
        assert!(matches!(state(observer.observe()), State::Running { .. }));
    }

    fn known(state: State, web_ui_enabled: bool) -> Daemon {
        Daemon {
            config: Config {
                listen: "127.0.0.1:6767".into(),
                relay_enabled: true,
                web_ui_enabled,
                log_path: "/tmp/daemon.log".into(),
            },
            state,
        }
    }

    #[test]
    fn web_ui_needs_a_running_daemon_with_the_feature_on_tcp() {
        let running = |listen: &str| State::Running {
            endpoint: Endpoint::parse(listen).unwrap(),
            relay_enabled: false,
        };
        assert_eq!(
            known(running("0.0.0.0:80"), true).web_ui_url().as_deref(),
            Some("http://127.0.0.1:80")
        );
        assert_eq!(known(running("127.0.0.1:1"), false).web_ui_url(), None);
        assert_eq!(known(running("/run/paseo.sock"), true).web_ui_url(), None);
        assert_eq!(known(State::Stopped, true).web_ui_url(), None);
    }

    #[test]
    fn relay_is_live_while_running_and_configured_otherwise() {
        assert!(known(State::Stopped, false).relay_enabled());
        let running = State::Running {
            endpoint: Endpoint::Unix("/run/paseo.sock".into()),
            relay_enabled: false,
        };
        assert!(!known(running, false).relay_enabled());
    }
}

#[cfg(test)]
mod interop {
    use super::*;
    use crate::config::Settings;
    use std::time::{Duration, Instant};

    /// Needs a scratch home (daemon running or not):
    /// `PASEO_TRAY_TEST_HOME=/tmp/scratch cargo test --release -- --ignored --nocapture daemon::interop`
    #[test]
    #[ignore]
    fn observes_a_real_daemon_quickly() {
        let home = std::env::var("PASEO_TRAY_TEST_HOME").expect("PASEO_TRAY_TEST_HOME");
        let cli = Cli::new(&Settings {
            home: Some(home.into()),
            ..Settings::default()
        })
        .unwrap();
        // utime + stime of this process, in clock ticks (10 ms); Linux only.
        let cpu_ticks = || {
            let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
            // Fields after the command name start at field 3 (state); utime is field 14.
            let fields: Vec<&str> = stat[stat.rfind(')')? + 2..].split(' ').collect();
            Some(fields[11].parse::<u64>().ok()? + fields[12].parse::<u64>().ok()?)
        };
        let mut observer = Observer::new(cli);
        let start = Instant::now();
        let first = observer.observe();
        println!("first observation ({:?}): {first:?}", start.elapsed());
        assert!(matches!(first, Snapshot::Known(_)), "{first:?}");
        let ticks = cpu_ticks();
        let mut times: Vec<Duration> = (0..1000)
            .map(|_| {
                let start = Instant::now();
                assert_eq!(observer.observe(), first);
                start.elapsed()
            })
            .collect();
        let cpu = match (ticks, cpu_ticks()) {
            (Some(before), Some(after)) => format!(
                "{:.3} ms/poll",
                (after - before) as f64 * 10.0 / times.len() as f64
            ),
            _ => "unmeasured".into(),
        };
        times.sort();
        println!(
            "steady state over {} polls: median {:?}, p99 {:?}, max {:?}, tray CPU {cpu}",
            times.len(),
            times[times.len() / 2],
            times[times.len() * 99 / 100],
            times[times.len() - 1]
        );
    }
}
