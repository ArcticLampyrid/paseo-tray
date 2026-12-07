//! Observing the daemon: one `Snapshot` per poll, read from paseo's own files and local RPC
//! without running the CLI. Mirrors what `paseo daemon status` reports (upstream
//! `packages/cli/src/commands/daemon/status.ts`): the lifecycle comes from the instance
//! lock, the live relay state from `daemon.get_status`.

use crate::{
    cli::Cli,
    home::{Config, Credential, Lock},
    rpc::{self, Endpoint},
};
use anyhow::Result;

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
        let home = self.cli.home();
        let config = Config::read(home)?;
        let state = match Lock::read_live(home)? {
            None => State::Stopped,
            Some(lock) => match lock.listen.clone() {
                None => State::Starting,
                Some(endpoint) => State::Running {
                    relay_enabled: self.status(&lock, &endpoint)?.relay_enabled,
                    endpoint,
                },
            },
        };
        if !matches!(state, State::Running { .. }) {
            self.connection = None;
        }
        Ok(Daemon { config, state })
    }

    /// Asks the instance holding `lock`, reusing the connection to it if there is one.
    fn status(&mut self, lock: &Lock, endpoint: &Endpoint) -> Result<rpc::DaemonStatus> {
        let reused = self.connection.take().filter(|(owner, _)| owner == lock);
        if let Some((owner, mut connection)) = reused {
            // The daemon may have closed an idle connection; then connect afresh, once.
            if let Ok(status) = connection.status() {
                self.connection = Some((owner, connection));
                return Ok(status);
            }
        }
        let credential = Credential::read(self.cli.home())?;
        let mut connection = rpc::Connection::open(endpoint, credential.as_ref())
            .map_err(|e| e.context(format!("cannot reach the daemon at {endpoint}")))?;
        let status = connection.status()?;
        self.connection = Some((lock.clone(), connection));
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Settings, home::tests::write_lock, rpc::mock};
    use serde_json::json;
    use std::{fs, path::Path, sync::atomic::Ordering};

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

        let daemon = mock::spawn(
            json!({ "daemonStatusRpc": true }),
            json!({ "enabled": true }),
        );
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
        assert_eq!(daemon.connections.load(Ordering::SeqCst), 1, "kept open");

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

        let daemon = mock::spawn(json!({}), json!(null));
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
