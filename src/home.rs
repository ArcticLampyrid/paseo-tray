//! Paseo's own files in its home directory: the instance lock (`paseo.pid`), the persisted
//! config (`config.json`) and the local credential. Together with the daemon's local RPC
//! they are the single source of truth for observing the daemon. Each file is validated
//! here, once, and handed on as typed values.
//!
//! Formats follow upstream `packages/server/src/server/` in the Paseo repo: `paseo-home.ts`,
//! `pid-lock.ts`, `persisted-config.ts`, `daemon-files.ts` and `local-credential.ts`.

use crate::rpc::Endpoint;
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use std::{
    fmt, fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    thread,
    time::{Duration, SystemTime},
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
        let main = if Endpoint::is_socket(&listen) {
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
    pub pid: u32,
    /// An ISO 8601 UTC timestamp (`Date.toISOString`); kept verbatim, as it also identifies
    /// the instance.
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
            pid: Some(raw.pid)
                // Never a real daemon's, and as signal targets 0 and negatives mean groups.
                .filter(|&pid| pid > 0 && i32::try_from(pid).is_ok())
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

    /// Upstream `isPidLockOwnerRunning` (`pid-lock.ts`): a lock written during another boot
    /// is abandoned however alive its pid looks, since the pid may have been reused.
    fn owner_running(&self) -> Result<bool> {
        Ok(self.written_during_this_boot()
            && process_alive(self.pid).context("checking whether the daemon process is alive")?)
    }

    /// Upstream `writtenDuringThisBoot`: boot ids where both sides have one (Linux), else
    /// the lock's start time against the boot instant.
    fn written_during_this_boot(&self) -> bool {
        match (&self.boot_id, boot_id()) {
            (Some(lock), Some(this)) if !lock.is_empty() => lock == this,
            _ => !precedes_this_boot(&self.started_at, SystemTime::now(), uptime()),
        }
    }
}

/// This boot's id, as upstream `readBootId` reads it.
#[cfg(target_os = "linux")]
fn boot_id() -> Option<&'static str> {
    static THIS_BOOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    THIS_BOOT
        .get_or_init(|| {
            fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .ok()
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty())
        })
        .as_deref()
}

#[cfg(not(target_os = "linux"))]
fn boot_id() -> Option<&'static str> {
    None
}

/// Uptime has whole-second resolution on some platforms, so the derived boot instant is
/// only that exact; upstream allows the same tolerance.
const BOOT_INSTANT_TOLERANCE: Duration = Duration::from_secs(5);

/// Upstream `precedesThisBoot`. An unparseable time or unknown uptime cannot prove it.
fn precedes_this_boot(started_at: &str, now: SystemTime, uptime: Option<Duration>) -> bool {
    let (Ok(stamped), Some(uptime)) = (DateTime::parse_from_rfc3339(started_at), uptime) else {
        return false;
    };
    // Compared as `DateTime`, which spans dates `SystemTime` cannot hold on every
    // platform (Windows' starts in 1601).
    now.checked_sub(uptime + BOOT_INSTANT_TOLERANCE)
        .is_some_and(|boot| stamped.to_utc() < DateTime::<Utc>::from(boot))
}

/// Time since boot, as Node's `os.uptime` reads it.
#[cfg(target_os = "linux")]
fn uptime() -> Option<Duration> {
    let text = fs::read_to_string("/proc/uptime").ok()?;
    Duration::try_from_secs_f64(text.split_whitespace().next()?.parse().ok()?).ok()
}

#[cfg(windows)]
fn uptime() -> Option<Duration> {
    // SAFETY: no arguments, no failure mode.
    let millis = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
    Some(Duration::from_millis(millis))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn uptime() -> Option<Duration> {
    None
}

/// Upstream `isPidRunning` (`process.kill(pid, 0)`): a process we may not signal is alive.
#[cfg(unix)]
fn process_alive(pid: u32) -> std::io::Result<bool> {
    use rustix::{io::Errno, process::Pid};
    let pid = i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| std::io::Error::from(ErrorKind::InvalidInput))?;
    match rustix::process::test_kill_process(pid) {
        Ok(()) | Err(Errno::PERM) => Ok(true),
        Err(Errno::SRCH) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// What libuv does for `process.kill(pid, 0)` on Windows: open the process and ask whether
/// it has exited. A process we may not open (another user's, elevated) is alive.
#[cfg(windows)]
fn process_alive(pid: u32) -> std::io::Result<bool> {
    use windows::{
        core::{Error, Owned},
        Win32::{
            Foundation::{
                ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT,
                WIN32_ERROR,
            },
            System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
        },
    };
    // SAFETY: a plain call.
    let process = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        // SAFETY: a fresh handle, ours alone.
        Ok(process) => unsafe { Owned::new(process) },
        Err(error) => {
            return match WIN32_ERROR::from_error(&error) {
                // No such process.
                Some(ERROR_INVALID_PARAMETER) => Ok(false),
                Some(ERROR_ACCESS_DENIED) => Ok(true),
                _ => Err(error.into()),
            };
        }
    };
    // An exited process stays openable while anyone holds a handle; it is signalled.
    // SAFETY: a handle we own, open until the end of this function.
    match unsafe { WaitForSingleObject(*process, 0) } {
        WAIT_TIMEOUT => Ok(true),
        WAIT_OBJECT_0 => Ok(false),
        // Taken while `process` is still open, so closing it cannot overwrite the error.
        _ => Err(Error::from_thread().into()),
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
            "startedAt": chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "hostname": "test",
            "uid": 1000,
            "listen": listen,
        });
        fs::write(home.join(LOCK), lock.to_string()).unwrap();
    }

    #[test]
    fn home_comes_from_the_setting_with_tilde_expanded() {
        // Rooted on the current drive on Windows.
        let srv = std::path::absolute("/srv/paseo").unwrap();
        assert_eq!(resolve(Some(Path::new("/srv/paseo"))).unwrap(), srv);
        assert_eq!(
            resolve(Some(Path::new("~/scratch"))).unwrap(),
            dirs::home_dir().unwrap().join("scratch")
        );
        assert_eq!(
            resolve(Some(Path::new("/srv/./missing/../paseo/"))).unwrap(),
            srv,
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
        // As `path.resolve`: on Windows the path keeps the home's drive.
        assert!(config.log_path.is_absolute() && config.log_path.ends_with("var/log/p.log"));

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

        if boot_id().is_some() {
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
        }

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
    fn without_boot_ids_a_lock_older_than_the_boot_is_abandoned() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000); // 2027-01-15T08:00Z
        let hour = Some(Duration::from_secs(3600));
        assert!(precedes_this_boot("2027-01-15T06:59:00.000Z", now, hour));
        assert!(!precedes_this_boot("2027-01-15T07:30:00.000Z", now, hour));
        assert!(
            !precedes_this_boot("2027-01-15T06:59:57.000Z", now, hour),
            "within the tolerance"
        );
        assert!(
            precedes_this_boot("1500-01-01T00:00:00.000Z", now, hour),
            "before SystemTime's range on Windows"
        );
        assert!(!precedes_this_boot("x", now, hour), "unparseable");
        assert!(!precedes_this_boot("2000-01-01T00:00:00.000Z", now, None));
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
