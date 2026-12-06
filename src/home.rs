//! Paseo's own files in its home directory: the instance lock (`paseo.pid`), the persisted
//! config (`config.json`) and the local credential. Together with the daemon's local RPC
//! they are the single source of truth for observing the daemon. Each file is validated
//! here, once, and handed on as typed values.
//!
//! Formats follow upstream `packages/server/src/server/` in the Paseo repo: `paseo-home.ts`,
//! `pid-lock.ts`, `persisted-config.ts`, `daemon-files.ts` and `local-credential.ts`.

use crate::rpc::Endpoint;
use anyhow::{ensure, Context, Result};
use rustix::{io::Errno, process::Pid};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use std::{
    fmt, fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    sync::OnceLock,
    thread,
    time::Duration,
};

pub const LOCK: &str = "paseo.pid";
pub const CONFIG: &str = "config.json";
pub const CREDENTIAL: &str = "local-credential";

/// The daemon home: the `home` setting, else `$PASEO_HOME`, else `~/.paseo`; `~` expanded,
/// made absolute and normalized as the CLI does (Node's `path.resolve`: lexically, so the
/// home need not exist yet).
pub fn resolve(configured: Option<&Path>) -> Result<PathBuf> {
    let raw = configured
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("PASEO_HOME").map(PathBuf::from))
        .unwrap_or_else(|| "~/.paseo".into());
    let expanded = match raw.strip_prefix("~") {
        Ok(rest) => dirs::home_dir()
            .context("cannot determine the user's home directory")?
            .join(rest),
        Err(_) => raw,
    };
    let absolute = std::path::absolute(&expanded)
        .with_context(|| format!("resolving the daemon home {}", expanded.display()))?;
    Ok(absolute
        .components()
        .fold(PathBuf::new(), |mut path, part| {
            match part {
                Component::ParentDir => drop(path.pop()),
                Component::CurDir => {}
                part => path.push(part),
            }
            path
        }))
}

/// Reads `config.json` as `T`; a home without one reads as an empty version-1 config.
/// Unparseable JSON and versions other than 1 are errors, as they are for paseo itself.
pub fn read_config<T: DeserializeOwned>(home: &Path) -> Result<T> {
    let path = home.join(CONFIG);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => r#"{"version":1}"#.into(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let invalid = || format!("invalid config in {}", path.display());
    // Editors such as Notepad save a byte order mark, which paseo strips too.
    let config: Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).with_context(invalid)?;
    let version = config.get("version");
    ensure!(
        version.is_none_or(|v| *v == 1),
        "unsupported config version {} in {}; update paseo-tray",
        version.unwrap_or(&Value::Null),
        path.display()
    );
    serde_json::from_value(config).with_context(invalid)
}

/// The persisted settings the tray shows. Unset keys take paseo's defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The main configured listen address (`daemon.listen`).
    pub listen: String,
    pub relay_enabled: bool,
    pub web_ui_enabled: bool,
    pub log_path: PathBuf,
}

impl Config {
    pub fn read(home: &Path) -> Result<Config> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Persisted {
            daemon: Daemon,
            features: Features,
            log: Log,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Daemon {
            listen: Option<String>,
            relay: Flag,
        }
        #[derive(Deserialize, Default)]
        #[serde(default, rename_all = "camelCase")]
        struct Features {
            web_ui: Flag,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Flag {
            enabled: bool,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Log {
            file: LogFile,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct LogFile {
            path: Option<PathBuf>,
        }

        let persisted: Persisted = read_config(home)?;
        let listen = persisted
            .daemon
            .listen
            .unwrap_or_else(|| "127.0.0.1:6767".into());
        // Upstream `getMainListenAddress`: a TCP list's first entry is the main address.
        let main = if listen.starts_with('/') || listen.contains("://") {
            listen
        } else {
            listen.split(',').next().unwrap_or_default().trim().into()
        };
        Ok(Config {
            listen: main,
            relay_enabled: persisted.daemon.relay.enabled,
            web_ui_enabled: persisted.features.web_ui.enabled,
            log_path: home.join(persisted.log.file.path.unwrap_or("daemon.log".into())),
        })
    }
}

/// The instance lock a daemon supervisor holds while it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lock {
    pub pid: Pid,
    pub started_at: String,
    /// `None` until the daemon has bound its listener.
    pub listen: Option<Endpoint>,
    boot_id: Option<String>,
}

impl Lock {
    /// The lock of a running daemon; `None` if there is none or its owner is gone.
    pub fn read_live(home: &Path) -> Result<Option<Lock>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            pid: u32,
            started_at: String,
            /// Required, but `null` until the listener is bound.
            #[serde(deserialize_with = "Option::deserialize")]
            listen: Option<String>,
            boot_id: Option<String>,
        }

        let path = home.join(LOCK);
        // The supervisor writes its lock in place, so a read can catch it empty or half
        // written; upstream `readPidLock` retries too.
        let mut retries = 2;
        let raw: Raw = loop {
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            };
            match serde_json::from_str(&text) {
                Ok(raw) => break raw,
                Err(_) if retries > 0 => {
                    retries -= 1;
                    thread::sleep(Duration::from_millis(10));
                }
                // Still empty: abandoned between creating the file and writing it.
                Err(_) if text.is_empty() => return Ok(None),
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("unrecognised daemon lock {}", path.display()))
                }
            }
        };
        let lock = Lock {
            pid: i32::try_from(raw.pid)
                .ok()
                .and_then(Pid::from_raw)
                .with_context(|| format!("invalid pid in {}", path.display()))?,
            started_at: raw.started_at,
            listen: match raw.listen {
                None => None,
                Some(listen) => Some(Endpoint::parse(&listen).with_context(|| {
                    format!("unrecognised address \"{listen}\" in {}", path.display())
                })?),
            },
            boot_id: raw.boot_id,
        };
        Ok(lock.owner_running()?.then_some(lock))
    }

    /// Upstream `isPidLockOwnerRunning`: a lock from another boot is abandoned however alive
    /// its pid looks. Locks without a boot id (written by older paseo) are judged by pid alone.
    fn owner_running(&self) -> Result<bool> {
        static THIS_BOOT: OnceLock<Option<String>> = OnceLock::new();
        let this_boot = THIS_BOOT.get_or_init(|| {
            fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .ok()
                .map(|id| id.trim().to_owned())
        });
        if let (Some(lock), Some(this)) = (&self.boot_id, this_boot) {
            if lock != this {
                return Ok(false);
            }
        }
        match rustix::process::test_kill_process(self.pid) {
            Ok(()) | Err(Errno::PERM) => Ok(true),
            Err(Errno::SRCH) => Ok(false),
            Err(e) => Err(e).context("checking whether the daemon process is alive"),
        }
    }
}

/// The token that admits local clients without a password: 43 base64url characters
/// (upstream `readLocalCredential`). Never printed.
pub struct Credential(String);

impl Credential {
    /// `None` if the daemon has not written one (clients then connect without it).
    pub fn read(home: &Path) -> Result<Option<Credential>> {
        let path = home.join(CREDENTIAL);
        let token = match fs::read_to_string(&path) {
            Ok(token) => token.trim().to_owned(),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let base64url = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        ensure!(
            token.len() == 43 && token.bytes().all(base64url),
            "{} does not hold a valid credential",
            path.display()
        );
        Ok(Some(Credential(token)))
    }

    pub fn token(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credential(<redacted>)")
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A lock owned by this (live) test process.
    pub fn write_lock(home: &Path, listen: Option<&str>) {
        let lock = serde_json::json!({
            "pid": std::process::id(),
            "startedAt": "2026-01-01T00:00:00.000Z",
            "hostname": "test",
            "uid": 1000,
            "listen": listen,
        });
        fs::write(home.join(LOCK), lock.to_string()).unwrap();
    }

    #[test]
    fn home_comes_from_the_setting_with_tilde_expanded() {
        assert_eq!(
            resolve(Some(Path::new("/srv/paseo"))).unwrap(),
            Path::new("/srv/paseo")
        );
        assert_eq!(
            resolve(Some(Path::new("~/scratch"))).unwrap(),
            dirs::home_dir().unwrap().join("scratch")
        );
        assert_eq!(
            resolve(Some(Path::new("/srv/./missing/../paseo/"))).unwrap(),
            Path::new("/srv/paseo"),
            "normalized without touching the filesystem"
        );
    }

    #[test]
    fn a_missing_config_reads_as_paseo_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let config = Config::read(home).unwrap();
        assert_eq!(
            config,
            Config {
                listen: "127.0.0.1:6767".into(),
                relay_enabled: false,
                web_ui_enabled: false,
                log_path: home.join("daemon.log"),
            }
        );
    }

    #[test]
    fn config_values_are_read_and_validated() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let write = |text: &str| fs::write(home.join(CONFIG), text).unwrap();
        write(
            "\u{feff}{\"daemon\":{\"listen\":\"0.0.0.0:1, 10.0.0.1:2\",\"relay\":{\"enabled\":true}},\
             \"features\":{\"webUi\":{\"enabled\":true}},\"log\":{\"file\":{\"path\":\"/var/log/p.log\"}},\
             \"agents\":{}}",
        );
        let config = Config::read(home).unwrap();
        assert_eq!(config.listen, "0.0.0.0:1");
        assert!(config.relay_enabled && config.web_ui_enabled);
        assert_eq!(config.log_path, Path::new("/var/log/p.log"));

        write(r#"{"daemon":{"listen":"unix:///run/a,b.sock"},"log":{"file":{"path":"l.log"}}}"#);
        let config = Config::read(home).unwrap();
        assert_eq!(config.listen, "unix:///run/a,b.sock");
        assert_eq!(config.log_path, home.join("l.log"));

        write("{ not json");
        assert!(Config::read(home).is_err());
        write(r#"{"daemon":{"relay":{"enabled":"yes"}}}"#);
        assert!(Config::read(home).is_err(), "wrong types are not defaulted");
        write(r#"{"version":1}"#);
        assert!(Config::read(home).is_ok());
        write(r#"{"version":2}"#);
        let error = format!("{:#}", Config::read(home).unwrap_err());
        assert!(error.contains("unsupported config version 2"), "{error}");
    }

    #[test]
    fn locks_name_a_live_owner_or_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        assert_eq!(Lock::read_live(home).unwrap(), None, "no file");
        fs::write(home.join(LOCK), "").unwrap();
        assert_eq!(Lock::read_live(home).unwrap(), None, "empty file");

        write_lock(home, Some("127.0.0.1:1"));
        let lock = Lock::read_live(home)
            .unwrap()
            .expect("our own pid is alive");
        assert_eq!(lock.listen, Endpoint::parse("127.0.0.1:1"));

        let dead = r#"{"pid":2147483647,"startedAt":"x","hostname":"h","uid":1,"listen":null}"#;
        fs::write(home.join(LOCK), dead).unwrap();
        assert_eq!(Lock::read_live(home).unwrap(), None, "dead pid");

        let other_boot = format!(
            r#"{{"pid":{},"startedAt":"x","hostname":"h","uid":1,"listen":null,"bootId":"another-boot"}}"#,
            std::process::id()
        );
        fs::write(home.join(LOCK), other_boot).unwrap();
        assert_eq!(
            Lock::read_live(home).unwrap(),
            None,
            "written before a reboot"
        );

        fs::write(
            home.join(LOCK),
            r#"{"pid":0,"startedAt":"x","listen":null}"#,
        )
        .unwrap();
        assert!(Lock::read_live(home).is_err(), "invalid pid");
        let no_listen = format!(r#"{{"pid":{},"startedAt":"x"}}"#, std::process::id());
        fs::write(home.join(LOCK), no_listen).unwrap();
        assert!(Lock::read_live(home).is_err(), "listen is required");
        fs::write(home.join(LOCK), "{garbage").unwrap();
        assert!(Lock::read_live(home).is_err(), "unrecognised lock");
    }

    #[test]
    fn credentials_are_validated_trimmed_and_never_printed() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        assert!(Credential::read(home).unwrap().is_none());
        let token = format!("secret_{}", "A-".repeat(18));
        fs::write(home.join(CREDENTIAL), format!("{token}\n")).unwrap();
        let credential = Credential::read(home).unwrap().unwrap();
        assert_eq!(credential.token(), token);
        assert!(!format!("{credential:?}").contains("secret"));
        for bad in ["", "secret", &format!("{}=", &token[1..])] {
            fs::write(home.join(CREDENTIAL), bad).unwrap();
            let error = format!("{:#}", Credential::read(home).unwrap_err());
            assert!(
                !error.contains("secret"),
                "the token is not echoed: {error}"
            );
        }
    }
}
