//! Daemon password: hashed here and written into paseo's `config.json`, using
//! paseo's own scheme (bcrypt, cost 12, plain password; stored at
//! `daemon.auth.password`). A running daemon then reloads it live (paseo v0.22.0+).

use crate::{
    cli::Cli,
    daemon_config::{self, Reloaded},
    fsutil, home,
};
use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::path::Path;

const BCRYPT_COST: u32 = 12;
/// bcrypt ignores input past this many bytes.
pub const MAX_PASSWORD_BYTES: usize = 72;

const PATH: &str = "daemon.auth.password";

/// What became of a saved password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No daemon is running; the next one starts with it.
    Saved,
    /// The running daemon reloaded it and requires it from now on.
    Live,
    /// The running daemon's `PASEO_PASSWORD` decides, not `config.json`.
    Overridden,
    /// The running daemon did not take it live (before v0.22.0): it needs a restart.
    NeedsRestart,
    /// The running daemon could not reload `config.json`.
    ReloadFailed(String),
}

impl Outcome {
    fn of(reloaded: &Reloaded) -> Outcome {
        let has = |paths: &[String]| paths.iter().any(|p| p == PATH);
        if has(&reloaded.override_controlled_paths) {
            Outcome::Overridden
        } else if has(&reloaded.applied_paths) {
            Outcome::Live
        } else {
            // Restart-required, or not reported at all: either way only a restart is sure
            // to load it.
            Outcome::NeedsRestart
        }
    }

    pub fn restart_needed(&self) -> bool {
        matches!(self, Outcome::NeedsRestart | Outcome::ReloadFailed(_))
    }

    pub fn message(&self) -> String {
        match self {
            Outcome::Saved => "Password saved. The daemon will require it from its next start, \
                               unless PASEO_PASSWORD is set in its environment."
                .into(),
            Outcome::Live => "Password saved and applied: the daemon requires it now.".into(),
            Outcome::Overridden => "Password saved, but the running daemon's PASEO_PASSWORD \
                                    environment variable overrides it, so the daemon keeps \
                                    using that one."
                .into(),
            Outcome::NeedsRestart => {
                "Password saved. The running daemon needs a restart to use it.".into()
            }
            Outcome::ReloadFailed(error) => format!(
                "Password saved, but the daemon could not reload its config: {error}\n\
                 Restart the daemon to use the new password."
            ),
        }
    }
}

/// Writes the password, then has the daemon reload it unless the lock confirms that none
/// is running. Decided now, not when the dialog opened: a daemon started meanwhile must not
/// be left without the password, and an unknown one is asked (failing that, a restart is
/// offered).
pub fn save(cli: &Cli, password: &str) -> Result<Outcome> {
    set_password(cli.home(), password)?;
    if home::stopped(cli.home()) {
        return Ok(Outcome::Saved);
    }
    Ok(match daemon_config::reload(cli) {
        Ok(reloaded) => Outcome::of(&reloaded),
        Err(e) => Outcome::ReloadFailed(format!("{e:#}")),
    })
}

/// Into an existing `config.json`, or a new one that starts as paseo's own (relay off):
/// a file holding only the password would leave `daemon.relay.enabled` out, which starts the
/// daemon with the relay on (`home::Config`). Upstream's offline `set-password` has that
/// flaw; the tray does not copy it.
pub fn set_password(home: &Path, password: &str) -> Result<()> {
    // Hash first (it takes a few hundred ms): the read-modify-write below then only
    // spans microseconds, which keeps the window for racing a `paseo daemon config` edit tiny.
    let hash = bcrypt::hash(password, BCRYPT_COST).context("hashing the password")?;
    let existing = home::read_config(home)?;
    let contents = serde_json::to_string_pretty(&with_password_hash(existing, &hash))?;
    fsutil::write_atomically(&home.join(home::CONFIG), &format!("{contents}\n"))
}

/// Sets `daemon.auth.password`, leaving every other key untouched.
fn with_password_hash(mut config: Value, hash: &str) -> Value {
    let mut auth = &mut config;
    for key in ["daemon", "auth"] {
        if !auth.is_object() {
            *auth = Value::Object(Map::new());
        }
        auth = auth
            .as_object_mut()
            .expect("just ensured an object")
            .entry(key)
            .or_insert_with(|| Value::Object(Map::new()));
    }
    if !auth.is_object() {
        *auth = Value::Object(Map::new());
    }
    auth["password"] = Value::String(hash.into());
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn replaces_only_the_password_and_keeps_key_order() {
        let before = json!({
            "version": 1,
            "daemon": { "listen": "127.0.0.1:6767", "auth": { "password": "old", "other": 1 } },
            "features": { "webUi": { "enabled": true } }
        });
        let after = with_password_hash(before.clone(), "NEW");
        assert_eq!(
            after["daemon"]["auth"],
            json!({ "password": "NEW", "other": 1 })
        );
        assert_eq!(after["daemon"]["listen"], before["daemon"]["listen"]);
        assert_eq!(after["features"], before["features"]);
        assert_eq!(
            after.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["version", "daemon", "features"]
        );
    }

    #[test]
    fn creates_missing_sections() {
        let after = with_password_hash(json!({ "version": 1 }), "H");
        assert_eq!(after["daemon"]["auth"]["password"], "H");
    }

    #[test]
    fn a_new_config_starts_as_paseos_own_with_the_relay_off() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        set_password(home, "s3cret").unwrap();
        let mut config: Value = home::read_config(home).unwrap();
        assert!(config["daemon"]["auth"]["password"].is_string());
        assert_eq!(config["daemon"]["relay"]["enabled"], false);
        assert!(!home::Config::read(home).unwrap().relay_enabled);
        config["daemon"].as_object_mut().unwrap().remove("auth");
        assert_eq!(config, home::default_config(), "nothing else added");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(home.join("config.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "private, as paseo writes it");
        }
    }

    #[test]
    fn an_existing_config_keeps_its_relay_setting_or_lack_of_one() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::write(home.join("config.json"), r#"{"version":1}"#).unwrap();
        set_password(home, "s3cret").unwrap();
        let config: Value = home::read_config(home).unwrap();
        assert!(
            config["daemon"].get("relay").is_none(),
            "not the tray's to decide"
        );
    }

    fn reloaded(applied: &[&str], restart: &[&str], overridden: &[&str]) -> Reloaded {
        let owned = |paths: &[&str]| paths.iter().map(|p| p.to_string()).collect();
        Reloaded {
            applied_paths: owned(applied),
            restart_required_paths: owned(restart),
            override_controlled_paths: owned(overridden),
        }
    }

    #[test]
    fn the_reload_report_decides_the_outcome() {
        assert_eq!(Outcome::of(&reloaded(&[PATH], &[], &[])), Outcome::Live);
        assert_eq!(
            Outcome::of(&reloaded(&[], &["daemon.listen"], &[PATH])),
            Outcome::Overridden
        );
        assert_eq!(
            Outcome::of(&reloaded(&[], &[PATH], &[])),
            Outcome::NeedsRestart
        );
        assert_eq!(
            Outcome::of(&reloaded(&["daemon.relay.enabled"], &[], &[])),
            Outcome::NeedsRestart,
            "not reported as applied"
        );
    }

    #[test]
    fn only_a_password_not_in_use_offers_a_restart() {
        for outcome in [Outcome::Saved, Outcome::Live, Outcome::Overridden] {
            assert!(!outcome.restart_needed(), "{outcome:?}");
            assert!(!outcome.message().contains("restart"), "{outcome:?}");
        }
        assert!(Outcome::Overridden.message().contains("PASEO_PASSWORD"));
        assert!(Outcome::Saved.message().contains("PASEO_PASSWORD"));
        for outcome in [Outcome::NeedsRestart, Outcome::ReloadFailed("boom".into())] {
            assert!(outcome.restart_needed(), "{outcome:?}");
        }
        assert!(Outcome::ReloadFailed("boom".into())
            .message()
            .contains("boom"));
    }

    #[test]
    fn writes_a_verifiable_hash_to_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::write(
            home.join("config.json"),
            r#"{"version":1,"daemon":{"listen":"127.0.0.1:1"}}"#,
        )
        .unwrap();
        set_password(home, "s3cret").unwrap();
        let config: Value =
            serde_json::from_str(&fs::read_to_string(home.join("config.json")).unwrap()).unwrap();
        let hash = config["daemon"]["auth"]["password"].as_str().unwrap();
        assert!(hash.starts_with("$2b$12$"), "not a bcrypt cost-12 hash");
        assert!(bcrypt::verify("s3cret", hash).unwrap());
        assert_eq!(config["daemon"]["listen"], "127.0.0.1:1");
    }
}

#[cfg(test)]
mod interop {
    /// `PASEO_TRAY_TEST_HOME=/tmp/scratch PASEO_TRAY_TEST_PASSWORD=pw cargo test -- --ignored`
    /// writes a hash into a scratch home so a real daemon can be tried against it.
    #[test]
    #[ignore]
    fn write_password_into_scratch_home() {
        let home = std::env::var("PASEO_TRAY_TEST_HOME").expect("PASEO_TRAY_TEST_HOME");
        let password = std::env::var("PASEO_TRAY_TEST_PASSWORD").expect("PASEO_TRAY_TEST_PASSWORD");
        super::set_password(std::path::Path::new(&home), &password).unwrap();
    }

    /// The same against a daemon running on that home: it must take the password live.
    #[test]
    #[ignore]
    fn a_running_daemon_reloads_the_password() {
        let home = std::env::var("PASEO_TRAY_TEST_HOME").expect("PASEO_TRAY_TEST_HOME");
        let password = std::env::var("PASEO_TRAY_TEST_PASSWORD").expect("PASEO_TRAY_TEST_PASSWORD");
        let cli = crate::cli::Cli::new(&crate::config::Settings {
            home: Some(home.into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(super::save(&cli, &password).unwrap(), super::Outcome::Live);
    }
}
