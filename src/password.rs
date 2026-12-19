//! Daemon password: hashed here and written into paseo's `config.json`, using
//! paseo's own scheme (bcrypt, cost 12, plain password; stored at
//! `daemon.auth.password`). A running daemon then reloads it live (paseo v0.22.0+).

use crate::{
    cli::Cli,
    daemon_config::{self, Reloaded},
    fsutil, home,
};
use anyhow::{Context, Result};
use std::path::Path;

const BCRYPT_COST: u32 = 12;
/// bcrypt ignores input past this many bytes.
const MAX_PASSWORD_BYTES: usize = 72;

const PATH: &str = "daemon.auth.password";

/// A password the daemon can take: not empty, and within what bcrypt reads. Its `Debug`
/// is redacted and it is not `Clone`, so it moves from the dialog to the worker that hashes
/// it without being logged or kept in `state::AppState`.
#[derive(PartialEq, Eq)]
pub struct Password(String);

impl Password {
    pub fn new(text: String) -> Result<Password, &'static str> {
        if text.is_empty() {
            Err("Password cannot be empty")
        } else if text.len() > MAX_PASSWORD_BYTES {
            Err("Password is too long (at most 72 bytes)")
        } else {
            Ok(Password(text))
        }
    }
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(<redacted>)")
    }
}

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
pub fn save(cli: &Cli, password: &Password) -> Result<Outcome> {
    set_password(cli.home(), &password.0)?;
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
/// flaw; the tray does not copy it. A file paseo's schema rejects (`home::ConfigDocument`),
/// which setting the password in could mean destroying something, is left untouched.
pub fn set_password(home: &Path, password: &str) -> Result<()> {
    // Hash first (it takes a few hundred ms): the read-modify-write below then only
    // spans microseconds, which keeps the window for racing a `paseo daemon config` edit tiny.
    let hash = bcrypt::hash(password, BCRYPT_COST).context("hashing the password")?;
    let hash = home::PasswordHash::try_from(hash).context("hashing the password")?;
    let mut config = home::ConfigDocument::read(home)?;
    config.set_password_hash(&hash);
    fsutil::write_atomically(&home.join(home::CONFIG), &config.to_pretty_json())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::fs;

    fn on_disk(home: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(home.join(home::CONFIG)).unwrap()).unwrap()
    }

    #[test]
    fn a_password_is_validated_once_and_never_printed() {
        assert_eq!(
            Password::new(String::new()),
            Err("Password cannot be empty")
        );
        assert!(Password::new("x".repeat(MAX_PASSWORD_BYTES + 1)).is_err());
        let password = Password::new("s3cret".into()).unwrap();
        assert!(!format!("{password:?}").contains("s3cret"));
    }

    fn hash_in(config: &Value) -> &str {
        config["daemon"]["auth"]["password"].as_str().unwrap()
    }

    #[test]
    fn a_new_config_starts_as_paseos_own_with_the_relay_off() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        set_password(home, "s3cret").unwrap();
        let mut config = on_disk(home);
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

    /// `COMPAT(relayOptInDefault)`: an existing file without the flag means relay on, and
    /// saving a password must not change that either way.
    #[test]
    fn an_existing_config_keeps_its_relay_setting_or_lack_of_one() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::write(home.join("config.json"), r#"{"version":1}"#).unwrap();
        assert!(home::Config::read(home).unwrap().relay_enabled);
        set_password(home, "s3cret").unwrap();
        assert!(
            on_disk(home)["daemon"].get("relay").is_none(),
            "not the tray's to decide"
        );
        assert!(home::Config::read(home).unwrap().relay_enabled);
    }

    /// Only the password changes: unknown keys, their order and their layout survive, so the
    /// file differs from before in the hash alone.
    #[test]
    fn everything_but_the_password_survives_byte_for_byte() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let before = |hash: &str| {
            format!(
                r#"{{
  "zeta": {{
    "nested": [
      1,
      "two",
      null
    ]
  }},
  "daemon": {{
    "relay": {{
      "enabled": true
    }},
    "auth": {{
      "password": "{hash}",
      "futureKey": {{}}
    }},
    "listen": "127.0.0.1:7000"
  }},
  "version": 1,
  "alpha": []
}}
"#
            )
        };
        let old = home::tests::bcrypt_shaped('o');
        fs::write(home.join(home::CONFIG), before(&old)).unwrap();
        set_password(home, "s3cret").unwrap();
        let after = fs::read_to_string(home.join(home::CONFIG)).unwrap();
        let hash = hash_in(&serde_json::from_str(&after).unwrap()).to_owned();
        assert_eq!(after, before(&hash));
    }

    #[test]
    fn sections_are_created_where_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::write(
            home.join(home::CONFIG),
            r#"{"version":1,"daemon":{"listen":"127.0.0.1:1"},"app":{}}"#,
        )
        .unwrap();
        set_password(home, "s3cret").unwrap();
        let config = on_disk(home);
        assert_eq!(
            config["daemon"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["listen", "auth"],
            "appended"
        );
        assert_eq!(
            config.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["version", "daemon", "app"]
        );
    }

    /// Legacy keys paseo still honours, or folds away when it rewrites the file itself, are
    /// not the password's business: saving one leaves them as they are.
    #[test]
    fn legacy_keys_are_not_migrated() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let legacy = json!({
            "daemon": {
                "allowedHosts": ["old.test"],
                "mcp": { "enabled": false, "injectIntoAgents": false }
            },
            "providers": { "openai": { "apiKey": "sk-legacy" } },
            "features": { "dictation": { "stt": { "provider": "OpenAI" } } }
        });
        fs::write(home.join(home::CONFIG), legacy.to_string()).unwrap();
        set_password(home, "s3cret").unwrap();
        let mut config = on_disk(home);
        config["daemon"].as_object_mut().unwrap().remove("auth");
        assert!(config == legacy, "config.json changed beyond the password");
    }

    #[test]
    fn a_byte_order_mark_is_accepted_and_not_written_back() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::write(
            home.join(home::CONFIG),
            "\u{feff}{\"version\":1,\"daemon\":{\"relay\":{\"enabled\":false}}}",
        )
        .unwrap();
        set_password(home, "s3cret").unwrap();
        let text = fs::read_to_string(home.join(home::CONFIG)).unwrap();
        assert!(text.starts_with('{'), "as paseo writes it");
        assert_eq!(on_disk(home)["daemon"]["relay"]["enabled"], false);
    }

    /// A document paseo's schema rejects is not the tray's to rewrite; in particular one
    /// whose root, `daemon` or `daemon.auth` is not an object cannot take the password
    /// without destroying what is there. The save fails, and the file keeps its exact bytes
    /// (`home::tests::every_consumer_refuses_what_paseo_refuses` covers the rest).
    #[test]
    fn a_malformed_config_is_refused_and_left_byte_for_byte() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cases = [
            ("[]", "not a JSON object"),
            (r#""str""#, "not a JSON object"),
            ("42", "not a JSON object"),
            ("null", "not a JSON object"),
            (r#"{"version":1,"daemon":"bad"}"#, "`daemon`"),
            (r#"{"version":1,"daemon":null}"#, "`daemon`"),
            (r#"{"version":1,"daemon":[]}"#, "`daemon`"),
            (r#"{"daemon":{"listen":"x","auth":"bad"}}"#, "`daemon.auth`"),
            (r#"{"daemon":{"auth":null}}"#, "`daemon.auth`"),
            (r#"{"daemon":{"auth":[]}}"#, "`daemon.auth`"),
            (r#"{"daemon":{"auth":{"password":"plain"}}}"#, "bcrypt"),
            (r#"{"daemon":{"listen":null}}"#, "`daemon.listen`"),
            (
                r#"{"daemon":{"relay":{"enabled":null}}}"#,
                "`daemon.relay.enabled`",
            ),
            (
                r#"{"version":2,"daemon":{}}"#,
                "unsupported config version 2",
            ),
            ("{ not json", "invalid config"),
        ];
        for (text, reason) in cases {
            fs::write(home.join(home::CONFIG), text).unwrap();
            let error = format!("{:#}", set_password(home, "s3cret").unwrap_err());
            assert!(error.contains(reason), "{text}: {error}");
            assert!(!error.contains("$2b$"), "{text}: the hash is not echoed");
            assert_eq!(
                fs::read(home.join(home::CONFIG)).unwrap(),
                text.as_bytes(),
                "{text}"
            );
        }
        let leftovers = fs::read_dir(home).unwrap().count();
        assert_eq!(leftovers, 1, "no temp file left behind");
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
        let password = super::Password::new(password).unwrap();
        assert_eq!(super::save(&cli, &password).unwrap(), super::Outcome::Live);
    }
}
