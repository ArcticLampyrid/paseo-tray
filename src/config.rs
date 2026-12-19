//! Tray settings: the only persistent state owned by this app.
//! Daemon configuration stays in paseo's own `config.json`.

use crate::fsutil;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fmt, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Explicit path to the `paseo` executable. `None` searches `PATH`.
    pub cli_path: Option<PathBuf>,
    /// Daemon home passed as `--home`. `None` uses paseo's default (`~/.paseo`).
    pub home: Option<PathBuf>,
    /// Start the daemon when the tray launches (if it is not already running).
    pub auto_start_daemon: bool,
    /// Stop the daemon when the tray quits.
    pub auto_stop_daemon: bool,
    /// Time between status polls.
    #[serde(rename = "poll_interval_secs")]
    pub poll_interval: PollInterval,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            cli_path: None,
            home: None,
            auto_start_daemon: true,
            auto_stop_daemon: true,
            poll_interval: PollInterval::default(),
        }
    }
}

impl Settings {
    /// What the tray runs on when its settings file cannot be read: the defaults, except
    /// that it neither starts nor stops a daemon the user may have configured otherwise.
    pub fn fail_safe() -> Self {
        Self {
            auto_start_daemon: false,
            auto_stop_daemon: false,
            ..Self::default()
        }
    }

    /// Both name the same daemon: the same CLI and home.
    pub fn same_target(&self, other: &Settings) -> bool {
        (&self.cli_path, &self.home) == (&other.cli_path, &other.home)
    }
}

pub const MIN_POLL_INTERVAL_SECS: u64 = 1;
pub const MAX_POLL_INTERVAL_SECS: u64 = 3600;

/// Whole seconds between polls, within `MIN_POLL_INTERVAL_SECS..=MAX_POLL_INTERVAL_SECS`.
/// The only way to build one checks that, from the settings file and the Settings dialog
/// alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct PollInterval(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidPollInterval;

impl fmt::Display for InvalidPollInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Poll interval must be a whole number of seconds from \
             {MIN_POLL_INTERVAL_SECS} to {MAX_POLL_INTERVAL_SECS}"
        )
    }
}

impl std::error::Error for InvalidPollInterval {}

impl PollInterval {
    pub fn duration(self) -> Duration {
        Duration::from_secs(self.0)
    }
}

impl Default for PollInterval {
    fn default() -> Self {
        PollInterval(5)
    }
}

impl TryFrom<u64> for PollInterval {
    type Error = InvalidPollInterval;

    fn try_from(secs: u64) -> Result<Self, InvalidPollInterval> {
        (MIN_POLL_INTERVAL_SECS..=MAX_POLL_INTERVAL_SECS)
            .contains(&secs)
            .then_some(PollInterval(secs))
            .ok_or(InvalidPollInterval)
    }
}

impl From<PollInterval> for u64 {
    fn from(interval: PollInterval) -> u64 {
        interval.0
    }
}

/// As typed in the Settings dialog: surrounding whitespace is ignored.
impl FromStr for PollInterval {
    type Err = InvalidPollInterval;

    fn from_str(text: &str) -> Result<Self, InvalidPollInterval> {
        text.trim()
            .parse::<u64>()
            .map_err(|_| InvalidPollInterval)?
            .try_into()
    }
}

impl fmt::Display for PollInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

pub fn path() -> Result<PathBuf> {
    dirs::config_dir()
        .map(|dir| dir.join("paseo-tray").join("config.toml"))
        .context("cannot determine the user config directory")
}

/// The settings the tray starts with.
#[derive(Debug, PartialEq)]
pub struct Loaded {
    pub settings: Settings,
    /// Why the file was not used, if it exists but cannot be: `settings` are then
    /// `Settings::fail_safe`.
    pub error: Option<String>,
}

pub fn load() -> Loaded {
    match path() {
        Ok(path) => load_from(&path),
        Err(e) => broken(e),
    }
}

/// A missing file is a first run, so the defaults; a broken one may have meant anything.
fn load_from(path: &Path) -> Loaded {
    match read(path) {
        Ok(settings) => Loaded {
            settings,
            error: None,
        },
        Err(e) => broken(e),
    }
}

fn broken(e: anyhow::Error) -> Loaded {
    Loaded {
        settings: Settings::fail_safe(),
        error: Some(format!(
            "settings not loaded, daemon auto start/stop off: {e:#}"
        )),
    }
}

fn read(path: &Path) -> Result<Settings> {
    match fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display())),
        // Not a dangling symlink: that names a file the user meant, which is gone.
        Err(e) if e.kind() == ErrorKind::NotFound && fs::symlink_metadata(path).is_err() => {
            Ok(Settings::default())
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn save(settings: &Settings) -> Result<()> {
    write(&path()?, settings)
}

fn write(path: &Path, settings: &Settings) -> Result<()> {
    fsutil::write_atomically(path, &toml::to_string_pretty(settings)?)
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, text).unwrap();
        (dir, path)
    }

    fn assert_broken(loaded: &Loaded, needle: &str) {
        assert_eq!(loaded.settings, Settings::fail_safe());
        let error = loaded.error.as_deref().expect("an error");
        assert!(error.contains(needle), "{error}");
    }

    #[test]
    fn a_missing_file_means_defaults_without_error() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = load_from(&dir.path().join("config.toml"));
        assert_eq!(
            loaded,
            Loaded {
                settings: Settings::default(),
                error: None
            }
        );
    }

    #[test]
    fn a_valid_file_is_read_and_missing_keys_default() {
        let (_dir, path) =
            file("home = \"/srv/paseo\"\nauto_stop_daemon = false\npoll_interval_secs = 3600\n");
        let loaded = load_from(&path);
        assert_eq!(loaded.error, None);
        assert_eq!(
            loaded.settings,
            Settings {
                home: Some("/srv/paseo".into()),
                auto_stop_daemon: false,
                poll_interval: PollInterval(3600),
                ..Settings::default()
            }
        );
    }

    #[test]
    fn malformed_toml_fails_safe_and_says_why() {
        let (_dir, path) = file("auto_start_daemon = tru");
        assert_broken(&load_from(&path), "parsing");
        let (_dir, path) = file("auto_start_daemon = \"yes\"");
        assert_broken(&load_from(&path), "parsing");
    }

    #[test]
    fn an_out_of_range_poll_interval_fails_safe() {
        for value in ["0", "3601", "-1", "\"5\""] {
            let (_dir, path) = file(&format!("poll_interval_secs = {value}"));
            assert_broken(&load_from(&path), "poll_interval_secs");
        }
    }

    #[test]
    fn an_unreadable_file_fails_safe() {
        // A directory where the file should be cannot be read as one.
        let dir = tempfile::tempdir().unwrap();
        assert_broken(&load_from(dir.path()), "reading");
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_not_a_first_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::os::unix::fs::symlink(dir.path().join("gone.toml"), &path).unwrap();
        assert_broken(&load_from(&path), "reading");
    }

    #[test]
    fn saves_atomically_and_reloads_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let settings = Settings {
            cli_path: Some("/opt/paseo".into()),
            auto_start_daemon: false,
            poll_interval: "42".parse().unwrap(),
            ..Settings::default()
        };
        write(&path, &settings).unwrap();
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("poll_interval_secs = 42"));
        assert_eq!(load_from(&path).settings, settings);
        write(&path, &Settings::default()).unwrap();
        assert_eq!(load_from(&path).settings, Settings::default());
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn poll_interval_is_checked_once_for_every_source() {
        assert_eq!(" 7 ".parse(), Ok(PollInterval(7)));
        assert_eq!("1".parse(), Ok(PollInterval(MIN_POLL_INTERVAL_SECS)));
        assert_eq!("3600".parse(), Ok(PollInterval(MAX_POLL_INTERVAL_SECS)));
        for bad in ["0", "3601", "-1", "1.5", "abc", ""] {
            assert_eq!(
                bad.parse::<PollInterval>(),
                Err(InvalidPollInterval),
                "{bad}"
            );
        }
        assert_eq!(PollInterval::default().duration(), Duration::from_secs(5));
    }
}
