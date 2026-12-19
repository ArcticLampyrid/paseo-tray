//! Paseo's own files in its home directory: the instance lock (`paseo.pid`), the worker's
//! owner endpoint record (`worker-owner-endpoint.json`), the persisted config
//! (`config.json`) and the local credential. Together with the daemon's local RPC they are
//! the single source of truth for observing the daemon. Each file is validated here, once,
//! and handed on as typed values.
//!
//! Formats follow upstream `packages/server/src/server/` in the Paseo repo: `paseo-home.ts`,
//! `pid-lock.ts`, `worker-owner-endpoint.ts`, `persisted-config.ts`, `daemon-files.ts` and
//! `local-credential.ts`.

use crate::rpc::{Endpoint, OwnerEndpoint};
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Deserialize, Deserializer};
use serde_json::{Map, Value};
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
pub const WORKER_OWNER_ENDPOINT: &str = "worker-owner-endpoint.json";
/// Every file an observation reads; a change to any of them can change what it sees.
pub const OBSERVED: [&str; 4] = [LOCK, CONFIG, CREDENTIAL, WORKER_OWNER_ENDPOINT];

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

/// Upstream `DEFAULT_DAEMON_LISTEN` (`daemon-config-layout.ts`): `daemon.listen` while unset.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:6767";
/// Upstream `DEFAULT_DAEMON_LOG_FILENAME`, relative to the home: `log.file.path` while unset.
pub const DEFAULT_LOG_FILE: &str = "daemon.log";
/// COMPAT(relayOptInDefault), upstream `config.ts` until 2027-01-31: a config that omits
/// `daemon.relay.enabled` starts the daemon with the relay on. Homes paseo creates say
/// `false` (`default_config`), so only an existing file reads as this.
pub const RELAY_ENABLED_IF_OMITTED: bool = true;
/// `features.webUi.enabled` while unset.
pub const WEB_UI_ENABLED_IF_OMITTED: bool = false;

/// What paseo writes into a home that has no `config.json` (upstream
/// `DEFAULT_PERSISTED_CONFIG`, `persisted-config.ts`), and so what such a home reads as.
/// Its explicit `relay.enabled: false` matters: an omitted one means "on" (see `Config`).
pub fn default_config() -> Value {
    serde_json::json!({
        "version": 1,
        "daemon": {
            "listen": DEFAULT_LISTEN,
            "cors": { "allowedOrigins": ["https://app.paseo.sh"] },
            "relay": { "enabled": false }
        },
        "app": { "baseUrl": "https://app.paseo.sh" }
    })
}

/// `config.json` as persisted, validated once against paseo's schema
/// (`PersistedConfigSchema`) as far as the tray relies on it: a JSON object whose `version`
/// is absent or 1, whose keys the tray reads have paseo's types, and whose `daemon` and
/// `daemon.auth`, where present, are objects. Every key is kept, in its order (serde_json's
/// `preserve_order`), unknown ones included: the tray rewrites the file only to set the
/// password, and must not drop or reorder what it does not know. Unlike paseo it does not
/// reject unknown keys; the daemon itself reports those when it starts.
pub struct ConfigDocument {
    /// Invariant: holds what `observed` was read from, and `daemon`/`daemon.auth` are
    /// objects where present.
    root: Map<String, Value>,
    observed: Config,
}

impl ConfigDocument {
    /// As paseo reads it (`readPersistedConfig` with `defaultsIfMissing`): a home without
    /// `config.json` reads as `default_config()`; any other failure to read it is an error.
    /// Unparseable JSON, versions other than 1 and anything else paseo's schema rejects at
    /// the keys checked are errors, as they are for paseo itself: a wrong type, `null`
    /// included, is never taken for "unset".
    pub fn read(home: &Path) -> Result<Self> {
        let path = home.join(CONFIG);
        let invalid = || format!("invalid config in {}", path.display());
        let root = match fs::read_to_string(&path) {
            // Editors such as Notepad save a byte order mark; paseo strips one
            // (`parseConfigText`).
            Ok(text) => serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text))
                .with_context(invalid)?,
            Err(e) if e.kind() == ErrorKind::NotFound => default_config(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let Value::Object(root) = root else {
            bail!("{}: not a JSON object", invalid());
        };
        let version = root.get("version");
        // `1.0` is 1 to JavaScript, and so to paseo's `z.literal(1)`.
        ensure!(
            version.is_none_or(|v| v.as_f64() == Some(1.0)),
            "unsupported config version {} in {}; update paseo-tray",
            version.unwrap_or(&Value::Null),
            path.display()
        );
        // Also proves `daemon` and `daemon.auth` objects where present, which
        // `set_password_hash` relies on.
        get::<PasswordHash>(&root, "daemon.auth.password").with_context(invalid)?;
        let observed = observe(&root, home).with_context(invalid)?;
        Ok(ConfigDocument { root, observed })
    }

    /// The settings the tray shows; unset keys take paseo's defaults.
    pub fn into_observed_config(self) -> Config {
        self.observed
    }

    /// Sets `daemon.auth.password`, creating `daemon` and `daemon.auth` where missing. Every
    /// other key stays as it is, in its place, legacy ones included. An existing `daemon` or
    /// `daemon.auth` that is not an object, which replacing would destroy, never gets this
    /// far: `read` refuses it.
    pub fn set_password_hash(&mut self, hash: &PasswordHash) {
        let mut object = &mut self.root;
        for key in ["daemon", "auth"] {
            object = match object.entry(key).or_insert_with(|| Map::new().into()) {
                Value::Object(inner) => inner,
                _ => unreachable!("`read` admits only objects at `daemon` and `daemon.auth`"),
            };
        }
        object.insert("password".into(), hash.0.clone().into());
    }

    /// As paseo writes it: `JSON.stringify(config, null, 2)` and a newline.
    pub fn to_pretty_json(&self) -> String {
        let text = serde_json::to_string_pretty(&self.root)
            .expect("a JSON value always serializes to a string");
        format!("{text}\n")
    }

    /// The whole document, for readers that interpret keys of their own (`daemon_config`).
    pub fn into_value(self) -> Value {
        Value::Object(self.root)
    }
}

/// Never printed whole: the document holds the password hash.
impl fmt::Debug for ConfigDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigDocument")
            .field("observed", &self.observed)
            .finish_non_exhaustive()
    }
}

/// The observed keys of `root`, held to paseo's schema: `daemon.listen` an optional
/// string, `daemon.relay.enabled` and `features.webUi.enabled` optional booleans,
/// `log.file.path` an optional non-empty string.
fn observe(root: &Map<String, Value>, home: &Path) -> Result<Config> {
    let listen: String = get(root, "daemon.listen")?.unwrap_or_else(|| DEFAULT_LISTEN.into());
    // Upstream `getMainListenAddress`: a TCP list's first entry is the main address.
    let main = if Endpoint::is_socket(&listen) {
        listen
    } else {
        listen.split(',').next().unwrap_or_default().trim().into()
    };
    let log_file: String = get(root, "log.file.path")?.unwrap_or_else(|| DEFAULT_LOG_FILE.into());
    ensure!(!log_file.is_empty(), "`log.file.path` is empty");
    Ok(Config {
        listen: main,
        relay_enabled: get(root, "daemon.relay.enabled")?.unwrap_or(RELAY_ENABLED_IF_OMITTED),
        web_ui_enabled: get(root, "features.webUi.enabled")?.unwrap_or(WEB_UI_ENABLED_IF_OMITTED),
        log_path: home.join(log_file),
    })
}

/// The value at the dotted `path` as a `T`; `None` if it or an object on the way is absent.
/// An object on the way that is something else, and a value that is not a `T`, are errors.
fn get<T: DeserializeOwned>(root: &Map<String, Value>, path: &str) -> Result<Option<T>> {
    let mut object = root;
    for (end, _) in path.match_indices('.') {
        let parent = &path[..end];
        let key = parent.rsplit_once('.').map_or(parent, |(_, key)| key);
        object = match object.get(key) {
            None => return Ok(None),
            Some(Value::Object(inner)) => inner,
            Some(_) => bail!("`{parent}` is not an object"),
        };
    }
    let key = path.rsplit_once('.').map_or(path, |(_, key)| key);
    object
        .get(key)
        .map(T::deserialize)
        .transpose()
        .with_context(|| format!("`{path}`"))
}

/// A bcrypt hash in the form paseo accepts at `daemon.auth.password` (upstream
/// `BcryptHashSchema`, `persisted-config.ts`). Never printed.
#[derive(Deserialize)]
#[serde(try_from = "String")]
pub struct PasswordHash(String);

impl TryFrom<String> for PasswordHash {
    type Error = anyhow::Error;

    /// Upstream's `/^\$2[aby]\$\d{2}\$[./A-Za-z0-9]{53}$/`; the message is upstream's too,
    /// and leaves the value out.
    fn try_from(hash: String) -> Result<Self> {
        let valid = match hash.as_bytes() {
            [b'$', b'2', b'a' | b'b' | b'y', b'$', c1, c2, b'$', rest @ ..] => {
                c1.is_ascii_digit()
                    && c2.is_ascii_digit()
                    && rest.len() == 53
                    && rest
                        .iter()
                        .all(|&b| b.is_ascii_alphanumeric() || b == b'.' || b == b'/')
            }
            _ => false,
        };
        ensure!(valid, "Expected a bcrypt hash");
        Ok(PasswordHash(hash))
    }
}

impl fmt::Debug for PasswordHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PasswordHash(<redacted>)")
    }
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
        ConfigDocument::read(home).map(ConfigDocument::into_observed_config)
    }
}

/// The lock confirms that no daemon runs on this home. A lock that cannot be read or
/// recognised is not "stopped": a daemon may be running.
pub fn stopped(home: &Path) -> bool {
    matches!(Lock::read_live(home), Ok(None))
}

/// The instance lock a daemon supervisor holds while it runs, completed with its worker's
/// owner endpoint where the supervisor did not publish one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lock {
    /// The supervisor's; `daemon.get_status` reports the worker's pid, which differs.
    stamp: Stamp,
    /// `None` until the daemon has bound its listener.
    pub listen: Option<Endpoint>,
    /// The running worker's, `None` while there is none.
    server_id: Option<String>,
    /// Where the daemon admits its owner without a credential; `None` for daemons before
    /// v0.22.0, and while not listening.
    pub owner_endpoint: Option<OwnerEndpoint>,
}

impl Lock {
    /// The lock of a running daemon; `None` if there is none or its owner is gone. As
    /// upstream's CLI reads it (`readLiveLock`): `isPidLockOwnerRunning`, then
    /// `withWorkerOwnerEndpoint`.
    pub fn read_live(home: &Path) -> Result<Option<Lock>> {
        /// Upstream `parsePidLockInfo`, field for field: a lock of any other shape is
        /// unrecognised, before anything is concluded from its pid. A stray `null` must not
        /// pass as an absent field and let a lock read as abandoned.
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            pid: u32,
            started_at: String,
            #[serde(rename = "hostname")]
            _hostname: String,
            #[serde(rename = "uid")]
            _uid: f64,
            /// Required, but `null` until the listener is bound.
            #[serde(deserialize_with = "Option::deserialize")]
            listen: Option<String>,
            /// Optional, and `null` while no worker runs.
            server_id: Option<String>,
            #[serde(rename = "desktopManaged", default, deserialize_with = "present")]
            _desktop_managed: Option<bool>,
            #[serde(rename = "heartbeat", default, deserialize_with = "only_true")]
            _heartbeat: Option<()>,
            #[serde(default, deserialize_with = "present")]
            owner_endpoint: Option<String>,
            #[serde(default, deserialize_with = "present")]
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
        let mut lock = Lock {
            stamp: Stamp {
                pid: valid_pid(raw.pid)
                    .with_context(|| format!("invalid pid in {}", path.display()))?,
                started_at: raw.started_at,
                boot_id: raw.boot_id,
            },
            listen: match raw.listen {
                None => None,
                Some(listen) => Some(Endpoint::parse(&listen).with_context(|| {
                    format!("unrecognised address \"{listen}\" in {}", path.display())
                })?),
            },
            // Upstream treats an empty one as none.
            server_id: raw.server_id.filter(|id| !id.is_empty()),
            // Upstream drops an empty one, so a lock without one is a lock with none.
            owner_endpoint: raw
                .owner_endpoint
                .filter(|published| !published.is_empty())
                .map(|published| owner_endpoint(&published, &path))
                .transpose()?,
        };
        if !lock.stamp.process_running()? {
            return Ok(None);
        }
        if lock.owner_endpoint.is_none() && lock.listen.is_some() {
            if let Some(server_id) = &lock.server_id {
                lock.owner_endpoint = worker_owner_endpoint(home, lock.stamp.pid, server_id)?;
            }
        }
        Ok(Some(lock))
    }
}

/// The owner endpoint `path` publishes.
fn owner_endpoint(published: &str, path: &Path) -> Result<OwnerEndpoint> {
    OwnerEndpoint::parse(published).with_context(|| {
        format!(
            "unrecognised owner endpoint \"{published}\" in {}",
            path.display()
        )
    })
}

/// Upstream `withWorkerOwnerEndpoint`, for a supervisor from before v0.22.0 that runs a
/// newer worker after an in-place upgrade: it leaves the owner endpoint out of its lock, so
/// the worker publishes it in a record of its own. The record counts only while the worker
/// that wrote it runs under the supervisor holding the lock, serving as `server_id`; a
/// missing, unparseable, stale or unrelated record is no record. A matching record whose
/// endpoint is not local IPC, empty included, is an error, never a reason to fall back to
/// the listener: upstream uses it verbatim, and its connection fails.
fn worker_owner_endpoint(
    home: &Path,
    supervisor: u32,
    server_id: &str,
) -> Result<Option<OwnerEndpoint>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Record {
        pid: u32,
        supervisor_pid: u32,
        server_id: String,
        owner_endpoint: String,
        started_at: String,
        #[serde(default, deserialize_with = "present")]
        boot_id: Option<String>,
    }

    let path = home.join(WORKER_OWNER_ENDPOINT);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    // Written atomically, so a record that does not parse is not a record (upstream
    // `readRecord`).
    let Ok(record) = serde_json::from_str::<Record>(&text) else {
        return Ok(None);
    };
    let Some(pid) = valid_pid(record.pid) else {
        return Ok(None);
    };
    let worker = Stamp {
        pid,
        started_at: record.started_at,
        boot_id: record.boot_id,
    };
    if record.supervisor_pid != supervisor
        || record.server_id != server_id
        || !worker.process_running()?
    {
        return Ok(None);
    }
    owner_endpoint(&record.owner_endpoint, &path).map(Some)
}

/// A field that may be missing but is never `null`; with `#[serde(default)]`, missing
/// reads as `None`.
pub(crate) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// A flag that may be missing but is otherwise `true` (upstream's lock `heartbeat`).
fn only_true<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<()>, D::Error> {
    match bool::deserialize(deserializer)? {
        true => Ok(Some(())),
        false => Err(serde::de::Error::custom("expected true")),
    }
}

/// Never a real process's, and as signal targets 0 and negatives mean groups.
fn valid_pid(pid: u32) -> Option<u32> {
    Some(pid).filter(|&pid| pid > 0 && i32::try_from(pid).is_ok())
}

/// What a record names its writer by: the daemon's lock, the worker's endpoint record.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    pid: u32,
    /// An ISO 8601 UTC timestamp (`Date.toISOString`); kept verbatim, as it also identifies
    /// the instance.
    started_at: String,
    boot_id: Option<String>,
}

impl Stamp {
    /// Upstream `isStampedProcessRunning` (`pid-lock.ts`): a record written during another
    /// boot is abandoned however alive its pid looks, since the pid may have been reused.
    fn process_running(&self) -> Result<bool> {
        Ok(self.written_during_this_boot()
            && process_alive(self.pid).context("checking whether the daemon process is alive")?)
    }

    /// Upstream `writtenDuringThisBoot`: boot ids where both sides have one (Linux), else
    /// the start time against the boot instant.
    fn written_during_this_boot(&self) -> bool {
        match (&self.boot_id, boot_id()) {
            (Some(stamped), Some(this)) if !stamped.is_empty() => stamped == this,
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

    use serde_json::json;

    /// Now, as upstream stamps records.
    pub fn now() -> String {
        DateTime::<Utc>::from(SystemTime::now())
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    /// A lock owned by this (live) test process.
    pub fn write_lock(home: &Path, listen: Option<&str>) {
        write_lock_with(home, listen, json!({}));
    }

    /// A lock owned by this test process, with `fields` added or overriding.
    pub fn write_lock_with(home: &Path, listen: Option<&str>, fields: Value) {
        let mut lock = json!({
            "pid": std::process::id(),
            "startedAt": now(),
            "hostname": "test",
            "uid": 1000,
            "listen": listen,
        });
        lock.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        fs::write(home.join(LOCK), lock.to_string()).unwrap();
    }

    /// A worker record published by this (live) test process, with `fields` overriding.
    pub fn write_worker_record(home: &Path, owner_endpoint: &str, fields: Value) {
        let mut record = json!({
            "pid": std::process::id(),
            "supervisorPid": std::process::id(),
            "serverId": "srv_test",
            "ownerEndpoint": owner_endpoint,
            "startedAt": now(),
        });
        if let Some(this) = boot_id() {
            record["bootId"] = json!(this);
        }
        record
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        fs::write(home.join(WORKER_OWNER_ENDPOINT), record.to_string()).unwrap();
    }

    /// Owner endpoints as this platform's daemon publishes them.
    pub fn owner_path(name: &str) -> String {
        if cfg!(windows) {
            format!(r"\\.\pipe\paseo-owner-{name}")
        } else {
            format!("/run/user/1000/paseo/owner-{name}.sock")
        }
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

    /// Upstream `COMPAT(relayOptInDefault)`: only an explicit flag decides; an omitted one
    /// means on. A home without a config reads as the one paseo would write, relay off.
    #[test]
    fn an_omitted_relay_flag_means_on_but_a_missing_config_means_off() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let relay = || Config::read(home).unwrap().relay_enabled;
        assert!(!relay(), "no config.json: paseo writes relay.enabled false");
        let write = |text: &str| fs::write(home.join(CONFIG), text).unwrap();
        write(r#"{"version":1}"#);
        assert!(relay(), "omitted");
        write(r#"{"daemon":{"relay":{}}}"#);
        assert!(relay(), "omitted inside relay");
        write(r#"{"daemon":{"relay":{"enabled":false}}}"#);
        assert!(!relay());
        write(r#"{"daemon":{"relay":{"enabled":true}}}"#);
        assert!(relay());
        write(r#"{"daemon":{"relay":{"enabled":null}}}"#);
        assert!(Config::read(home).is_err(), "null is invalid, not on");
        write(r#"{"daemon":{"relay":null}}"#);
        assert!(Config::read(home).is_err());
        write(r#"{"version":2}"#);
        let error = format!("{:#}", Config::read(home).unwrap_err());
        assert!(error.contains("unsupported config version 2"), "{error}");
    }

    /// A hash of the form paseo accepts at `daemon.auth.password`.
    pub fn bcrypt_shaped(fill: char) -> String {
        format!("$2b$12${}", String::from(fill).repeat(53))
    }

    /// Paseo's schema (`PersistedConfigSchema`) at every key `ConfigDocument` checks, with
    /// the parents on the way: what it rejects, the tray rejects, `null` included.
    pub const MALFORMED: [(&str, &str); 16] = [
        (r#"{"daemon":null}"#, "`daemon` is not an object"),
        (r#"{"daemon":"bad"}"#, "`daemon` is not an object"),
        (r#"{"daemon":[]}"#, "`daemon` is not an object"),
        (r#"{"daemon":{"listen":null}}"#, "`daemon.listen`"),
        (r#"{"daemon":{"listen":6767}}"#, "`daemon.listen`"),
        (
            r#"{"daemon":{"relay":null}}"#,
            "`daemon.relay` is not an object",
        ),
        (
            r#"{"daemon":{"relay":{"enabled":null}}}"#,
            "`daemon.relay.enabled`",
        ),
        (
            r#"{"daemon":{"relay":{"enabled":"yes"}}}"#,
            "`daemon.relay.enabled`",
        ),
        (
            r#"{"daemon":{"auth":null}}"#,
            "`daemon.auth` is not an object",
        ),
        (
            r#"{"daemon":{"auth":"bad"}}"#,
            "`daemon.auth` is not an object",
        ),
        (
            r#"{"daemon":{"auth":[]}}"#,
            "`daemon.auth` is not an object",
        ),
        (
            r#"{"daemon":{"auth":{"password":null}}}"#,
            "`daemon.auth.password`",
        ),
        (
            r#"{"daemon":{"auth":{"password":"plain"}}}"#,
            "Expected a bcrypt hash",
        ),
        (
            r#"{"features":{"webUi":{"enabled":null}}}"#,
            "`features.webUi.enabled`",
        ),
        (r#"{"log":{"file":{"path":null}}}"#, "`log.file.path`"),
        (
            r#"{"log":{"file":{"path":""}}}"#,
            "`log.file.path` is empty",
        ),
    ];

    #[test]
    fn a_config_document_is_held_to_paseos_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let write = |text: &str| fs::write(home.join(CONFIG), text).unwrap();
        let more = [
            (r#"{"log":{"file":null}}"#, "`log.file` is not an object"),
            (r#"{"log":"daemon.log"}"#, "`log` is not an object"),
            (
                r#"{"features":{"webUi":[]}}"#,
                "`features.webUi` is not an object",
            ),
            (
                r#"{"daemon":{"auth":{"password":42}}}"#,
                "`daemon.auth.password`",
            ),
        ];
        for (text, reason) in MALFORMED.into_iter().chain(more) {
            write(text);
            let error = format!("{:#}", ConfigDocument::read(home).unwrap_err());
            assert!(
                error.contains("invalid config in") && error.contains(reason),
                "{text}: {error}"
            );
        }
        let hash = bcrypt_shaped('x');
        write(&format!(
            r#"{{"daemon":{{"listen":"","auth":{{"password":"{hash}"}}}},
                "log":{{}},"features":{{"webUi":{{}}}},"other":null}}"#
        ));
        let config = Config::read(home).unwrap();
        assert_eq!(config.listen, "", "an empty listen passes paseo's schema");
        assert_eq!(config.log_path, home.join(DEFAULT_LOG_FILE));
        assert!(!config.web_ui_enabled);
        write(r#"{"daemon":{"auth":{}}}"#);
        assert!(ConfigDocument::read(home).is_ok(), "no password yet");
    }

    #[test]
    fn password_hashes_have_the_form_paseo_accepts() {
        let valid = |hash: &str| PasswordHash::try_from(hash.to_owned()).is_ok();
        let real = bcrypt::hash("pw", 4).unwrap();
        assert!(valid(&real), "what the bcrypt crate writes");
        for prefix in ["$2a$", "$2b$", "$2y$"] {
            assert!(valid(&format!(
                "{prefix}10${}",
                "./aZ09".repeat(9)[..53].to_owned()
            )));
        }
        for invalid in [
            String::new(),
            "plain".into(),
            format!("$2x$12${}", "a".repeat(53)),
            format!("$2b$1${}", "a".repeat(54)),
            format!("$2b$12${}", "a".repeat(52)),
            format!("$2b$12${}", "a".repeat(54)),
            format!("$2b$12${}+", "a".repeat(52)),
        ] {
            assert!(!valid(&invalid), "{invalid}");
        }
        let error = format!(
            "{:#}",
            PasswordHash::try_from("secret".to_owned()).unwrap_err()
        );
        assert!(
            !error.contains("secret"),
            "the value is not echoed: {error}"
        );
    }

    #[test]
    fn a_config_document_is_an_object_of_version_one() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let write = |text: &str| fs::write(home.join(CONFIG), text).unwrap();
        let read = || ConfigDocument::read(home).map(ConfigDocument::into_value);
        assert_eq!(read().unwrap(), default_config(), "no file");
        for root in ["[]", r#""str""#, "42", "null", "true"] {
            write(root);
            let error = format!("{:#}", read().unwrap_err());
            assert!(error.contains("not a JSON object"), "{root}: {error}");
        }
        for version in ["1", "1.0", "1e0"] {
            write(&format!(r#"{{"version":{version}}}"#));
            assert!(read().is_ok(), "{version} is 1 to paseo");
        }
        for version in ["2", "0", r#""1""#, "null", "[]"] {
            write(&format!(r#"{{"version":{version}}}"#));
            let error = format!("{:#}", read().unwrap_err());
            assert!(error.contains("unsupported config version"), "{error}");
        }
        write("\u{feff}{\"b\":1,\"a\":2}");
        let keys: Vec<_> = read()
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            keys,
            ["b", "a"],
            "one byte order mark stripped, key order kept"
        );
        write("\u{feff}\u{feff}{}");
        assert!(read().is_err(), "paseo strips only one");
    }

    #[test]
    fn setting_the_password_hash_creates_sections_and_keeps_everything_else() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let hash = PasswordHash::try_from(bcrypt_shaped('n')).unwrap();
        let set = |text: &str| {
            fs::write(home.join(CONFIG), text).unwrap();
            let mut config = ConfigDocument::read(home).unwrap();
            config.set_password_hash(&hash);
            config
        };

        let config = set(r#"{"z":1,"version":1}"#);
        assert_eq!(
            config.to_pretty_json(),
            format!(
                "{{\n  \"z\": 1,\n  \"version\": 1,\n  \"daemon\": {{\n    \"auth\": {{\n      \
                 \"password\": \"{}\"\n    }}\n  }}\n}}\n",
                bcrypt_shaped('n')
            )
        );
        let old = bcrypt_shaped('o');
        let config = set(&format!(
            r#"{{"daemon":{{"auth":{{"x":0,"password":"{old}","y":[]}},"listen":"l"}}}}"#
        ))
        .into_value();
        assert_eq!(
            config,
            json!({ "daemon": {
                "auth": { "x": 0, "password": bcrypt_shaped('n'), "y": [] },
                "listen": "l"
            } })
        );
        let auth = config["daemon"]["auth"].as_object().unwrap();
        assert_eq!(
            auth.keys().collect::<Vec<_>>(),
            ["x", "password", "y"],
            "in place"
        );
    }

    #[test]
    fn a_config_document_never_prints_its_password_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let mut config = ConfigDocument::read(home).unwrap();
        let hash = PasswordHash::try_from(bcrypt_shaped('s')).unwrap();
        assert!(!format!("{hash:?}").contains("sss"));
        config.set_password_hash(&hash);
        assert!(!format!("{config:?}").contains("sss"));
    }

    /// Validated once, in `ConfigDocument::read`, so every consumer refuses the same files:
    /// the observer, the settings window's save and the password, which also leaves the
    /// file byte for byte as it was.
    #[test]
    fn every_consumer_refuses_what_paseo_refuses() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cli = crate::cli::Cli::new(&crate::config::Settings {
            home: Some(home.into()),
            // Never reached; if it were, nothing real runs.
            cli_path: Some(home.join("no-such-paseo")),
            ..Default::default()
        })
        .unwrap();
        let edit = crate::daemon_config::Edit::Unset {
            path: "worktrees.root",
        };
        for (text, reason) in MALFORMED {
            fs::write(home.join(CONFIG), text).unwrap();
            let observed = format!("{:#}", Config::read(home).unwrap_err());
            let failed =
                crate::daemon_config::apply(&cli, std::slice::from_ref(&edit)).expect_err(text);
            assert_eq!(
                failed.rollback,
                crate::daemon_config::Rollback::Untouched,
                "{text}"
            );
            let saved = format!("{:#}", failed.cause);
            let password = format!(
                "{:#}",
                crate::password::set_password(home, "s3cret").unwrap_err()
            );
            for error in [observed, saved, password] {
                assert!(error.contains(reason), "{text}: {error}");
            }
            assert_eq!(
                fs::read(home.join(CONFIG)).unwrap(),
                text.as_bytes(),
                "{text}"
            );
        }
    }

    #[test]
    fn only_a_lock_that_names_no_live_owner_means_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        assert!(stopped(home), "no lock");
        write_lock(home, None);
        assert!(!stopped(home), "starting");
        write_lock(home, Some("127.0.0.1:1"));
        assert!(!stopped(home), "running");
        fs::write(home.join(LOCK), r#"{"pid":null}"#).unwrap();
        assert!(!stopped(home), "unrecognised: maybe running");
        let dead = r#"{"pid":2147483647,"startedAt":"x","hostname":"h","uid":1,"listen":null}"#;
        fs::write(home.join(LOCK), dead).unwrap();
        assert!(stopped(home), "abandoned");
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
    fn locks_publish_their_owner_endpoint() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let owner = owner_path("a");
        let fields = json!({ "serverId": "srv_test", "ownerEndpoint": owner });
        write_lock_with(home, Some("127.0.0.1:1"), fields);
        let lock = Lock::read_live(home).unwrap().unwrap();
        assert_eq!(lock.listen, Endpoint::parse("127.0.0.1:1"));
        assert_eq!(lock.owner_endpoint, OwnerEndpoint::parse(&owner));
        assert!(lock.owner_endpoint.is_some());

        write_lock(home, Some("127.0.0.1:1"));
        let lock = Lock::read_live(home).unwrap().unwrap();
        assert_eq!(lock.owner_endpoint, None, "a daemon before v0.22.0");
        write_lock_with(home, None, json!({ "serverId": null }));
        let lock = Lock::read_live(home).unwrap().unwrap();
        assert_eq!((lock.listen, lock.owner_endpoint), (None, None), "starting");
        write_lock_with(home, Some("127.0.0.1:1"), json!({ "ownerEndpoint": "" }));
        let lock = Lock::read_live(home).unwrap().unwrap();
        assert_eq!(
            lock.owner_endpoint, None,
            "empty is none, as upstream reads it"
        );

        for invalid in ["127.0.0.1:6767", "ws://127.0.0.1:6767/ws", "relative.sock"] {
            write_lock_with(
                home,
                Some("127.0.0.1:1"),
                json!({ "ownerEndpoint": invalid }),
            );
            let error = format!("{:#}", Lock::read_live(home).unwrap_err());
            assert!(error.contains("unrecognised owner endpoint"), "{error}");
        }
        write_lock_with(home, Some("127.0.0.1:1"), json!({ "ownerEndpoint": null }));
        assert!(Lock::read_live(home).is_err(), "never null");
        write_lock_with(home, Some("127.0.0.1:1"), json!({ "serverId": 1 }));
        assert!(Lock::read_live(home).is_err(), "wrong type");

        let dead = json!({ "pid": 2147483647, "serverId": "srv_test", "ownerEndpoint": owner });
        write_lock_with(home, Some("127.0.0.1:1"), dead);
        assert_eq!(Lock::read_live(home).unwrap(), None, "dead supervisor");
    }

    /// Upstream `withWorkerOwnerEndpoint`: after an in-place upgrade, an old supervisor's
    /// lock is completed from its new worker's record, and only from that.
    #[test]
    fn an_old_supervisors_lock_is_completed_by_its_workers_record() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let owner = |home: &Path| Lock::read_live(home).unwrap().unwrap().owner_endpoint;
        let legacy = json!({ "serverId": "srv_test" });
        write_lock_with(home, Some("127.0.0.1:1"), legacy.clone());
        assert_eq!(owner(home), None, "no record");

        write_worker_record(home, &owner_path("w"), json!({}));
        assert_eq!(
            owner(home),
            OwnerEndpoint::parse(&owner_path("w")),
            "a match"
        );

        let published = json!({ "serverId": "srv_test", "ownerEndpoint": owner_path("l") });
        write_lock_with(home, Some("127.0.0.1:1"), published);
        assert_eq!(
            owner(home),
            OwnerEndpoint::parse(&owner_path("l")),
            "the lock's own comes first"
        );

        write_lock(home, Some("127.0.0.1:1"));
        assert_eq!(owner(home), None, "a lock without a server id");
        write_lock_with(home, None, legacy.clone());
        assert_eq!(owner(home), None, "a lock that is not listening");

        write_lock_with(home, Some("127.0.0.1:1"), legacy);
        let ignored = [
            ("another supervisor", json!({ "supervisorPid": 2147483647 })),
            ("another server", json!({ "serverId": "srv_other" })),
            ("a dead worker", json!({ "pid": 2147483647 })),
            ("pid 0, a group", json!({ "pid": 0 })),
            ("a wrong type", json!({ "pid": "1" })),
            ("a null boot id", json!({ "bootId": null })),
            ("a missing field", json!({ "startedAt": null })),
        ];
        // Only provable where this boot is known: by its id (Linux), else by uptime
        // (Windows); elsewhere a live pid passes, as it does upstream.
        let before_this_boot = if boot_id().is_some() {
            Some(json!({ "bootId": "another-boot" }))
        } else if uptime().is_some() {
            Some(json!({ "startedAt": "2000-01-01T00:00:00.000Z" }))
        } else {
            None
        };
        let ignored = ignored
            .into_iter()
            .chain(before_this_boot.map(|fields| ("a worker from before this boot", fields)));
        for (case, fields) in ignored {
            write_worker_record(home, &owner_path("w"), fields);
            assert_eq!(owner(home), None, "{case}");
        }
        fs::write(home.join(WORKER_OWNER_ENDPOINT), "{garbage").unwrap();
        assert_eq!(owner(home), None, "unparseable");

        write_worker_record(home, "127.0.0.1:6767", json!({ "serverId": "srv_other" }));
        assert_eq!(owner(home), None, "an unrelated record is not validated");
        for invalid in ["127.0.0.1:6767", ""] {
            write_worker_record(home, invalid, json!({}));
            let error = format!("{:#}", Lock::read_live(home).unwrap_err());
            assert!(
                error.contains("unrecognised owner endpoint"),
                "{invalid:?}: {error}"
            );
        }
    }

    /// Upstream `parsePidLockInfo`: a lock of the wrong shape is unrecognised before its
    /// pid is looked at, so it can never read as abandoned (stopped, inviting a start).
    #[test]
    fn locks_of_the_wrong_shape_are_unrecognised_even_when_dead() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let dead = |fields: Value| {
            let mut all = json!({ "pid": 2147483647 });
            all.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            write_lock_with(home, Some("127.0.0.1:1"), all);
        };
        dead(json!({ "bootId": "x", "desktopManaged": true, "heartbeat": true }));
        assert_eq!(Lock::read_live(home).unwrap(), None, "well formed and dead");
        for (case, fields) in [
            ("a null boot id", json!({ "bootId": null })),
            ("a null owner endpoint", json!({ "ownerEndpoint": null })),
            ("a null desktopManaged", json!({ "desktopManaged": null })),
            (
                "a mistyped desktopManaged",
                json!({ "desktopManaged": "yes" }),
            ),
            ("a false heartbeat", json!({ "heartbeat": false })),
            ("a null heartbeat", json!({ "heartbeat": null })),
            ("a null hostname", json!({ "hostname": null })),
            ("a mistyped uid", json!({ "uid": "1000" })),
            ("a fractional pid", json!({ "pid": 1.5 })),
        ] {
            dead(fields);
            assert!(Lock::read_live(home).is_err(), "{case}");
        }
        let no_hostname = r#"{"pid":2147483647,"startedAt":"x","uid":1,"listen":null}"#;
        fs::write(home.join(LOCK), no_hostname).unwrap();
        assert!(Lock::read_live(home).is_err(), "hostname is required");
        let no_uid = r#"{"pid":2147483647,"startedAt":"x","hostname":"h","listen":null}"#;
        fs::write(home.join(LOCK), no_uid).unwrap();
        assert!(Lock::read_live(home).is_err(), "uid is required");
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
