//! "Launch at login". The OS-level registration (XDG entry, LaunchAgent, `Run` registry
//! value, scheduled task) is the only source of truth for the setting.
//!
//! On Windows, launching as administrator needs a scheduled task: the `Run` key cannot
//! elevate. Creating or deleting that task takes administrator rights, so `set` may show a
//! UAC prompt and blocks until it is answered; callers run it off the event loop.

use anyhow::{anyhow, ensure, Context, Error, Result};
// Only the Windows registrations (and their tests) touch a path here.
#[cfg(any(windows, test))]
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LaunchAtLogin {
    #[default]
    Off,
    /// With the user's own rights.
    User,
    /// Elevated where the user can be (Windows only).
    Admin,
}

impl LaunchAtLogin {
    /// From the settings dialog's checkboxes: "as administrator" counts only with
    /// "at login", and only where it is supported.
    pub fn from_choices(at_login: bool, as_admin: bool) -> Self {
        match (at_login, as_admin && supports_admin()) {
            (false, _) => LaunchAtLogin::Off,
            (true, false) => LaunchAtLogin::User,
            (true, true) => LaunchAtLogin::Admin,
        }
    }
}

pub const fn supports_admin() -> bool {
    cfg!(windows)
}

/// What is registered now. An administrator task wins over a user entry, should both
/// exist. A registration that cannot be read is an error, never "off": the caller would
/// take a failed query for a mode it need not register again.
pub fn current() -> Result<LaunchAtLogin> {
    Ok(if Task.registered()? {
        LaunchAtLogin::Admin
    } else if UserEntry.registered()? {
        LaunchAtLogin::User
    } else {
        LaunchAtLogin::Off
    })
}

/// Registers `mode`, leaving at most one registration, and failure-atomically: on error
/// the previous mode stays registered.
pub fn set(mode: LaunchAtLogin) -> Result<()> {
    ensure!(
        mode != LaunchAtLogin::Admin || supports_admin(),
        "launching as administrator is not supported here"
    );
    transition(&Task, &UserEntry, mode).context("updating launch at login")
}

/// One way of launching at login, as registered with the OS.
trait Registration {
    /// Whether it launches the tray at login.
    fn registered(&self) -> Result<bool>;
    /// Whether it exists at all: a `Run` value turned off in Task Manager exists without
    /// launching anything, until it is turned on there again.
    fn present(&self) -> Result<bool> {
        self.registered()
    }
    /// Turning off removes it, present or not.
    fn register(&self, on: bool) -> Result<()>;
}

/// A registration that can be put back exactly as it was, turned off in Task Manager or
/// not, after a later step fails.
trait Restorable: Registration {
    type Saved;
    fn save(&self) -> Result<Self::Saved>;
    fn restore(&self, saved: &Self::Saved) -> Result<()>;
}

/// Moves what is registered to `mode`. The task step may need a UAC prompt, which may be
/// declined, so the user entry, which can always be put back, is changed around it and
/// restored, as it was, if the task step fails. An unwanted user entry is removed even
/// where it is turned off, so that turning it on in Task Manager cannot launch the tray
/// twice.
fn transition(task: &impl Registration, user: &impl Restorable, mode: LaunchAtLogin) -> Result<()> {
    let (had_task, had_user) = (task.registered()?, user.registered()?);
    let user_present = user.present()?;
    let (want_task, want_user) = (mode == LaunchAtLogin::Admin, mode == LaunchAtLogin::User);
    if want_task && !had_task {
        task.register(true)?;
        if user_present {
            if let Err(e) = user.register(false) {
                return Err(rolled_back(e, task.register(false)));
            }
        }
        return Ok(());
    }
    let user_changes = if want_user { !had_user } else { user_present };
    let saved = user_changes.then(|| user.save()).transpose()?;
    if user_changes {
        user.register(want_user)?;
    }
    if had_task && !want_task {
        if let Err(e) = task.register(false) {
            let undo = saved.map_or(Ok(()), |saved| user.restore(&saved));
            return Err(rolled_back(e, undo));
        }
    }
    Ok(())
}

/// `error`, with the failure to undo the steps before it, if undoing failed too: then the
/// registrations are not what they were, and the user must hear of it.
fn rolled_back(error: Error, undo: Result<()>) -> Error {
    match undo {
        Ok(()) => error,
        Err(undo) => anyhow!("{error:#}; undoing the earlier step also failed: {undo:#}"),
    }
}

/// The administrator logon task (Windows).
struct Task;

impl Registration for Task {
    fn registered(&self) -> Result<bool> {
        admin::exists()
    }

    fn register(&self, on: bool) -> Result<()> {
        if on {
            admin::create()
        } else {
            admin::delete()
        }
    }
}

/// The plain per-user entry: the `Run` key on Windows, `auto-launch` elsewhere.
struct UserEntry;

impl Registration for UserEntry {
    fn registered(&self) -> Result<bool> {
        user::is_enabled()
    }

    fn present(&self) -> Result<bool> {
        user::is_present()
    }

    fn register(&self, on: bool) -> Result<()> {
        user::set(on)
    }
}

impl Restorable for UserEntry {
    type Saved = user::Saved;

    fn save(&self) -> Result<user::Saved> {
        user::save()
    }

    fn restore(&self, saved: &user::Saved) -> Result<()> {
        user::restore(saved)
    }
}

#[cfg(not(windows))]
mod user {
    use anyhow::{Context, Result};
    use auto_launch::{AutoLaunch, AutoLaunchBuilder, MacOSLaunchMode};

    fn handle() -> Result<AutoLaunch> {
        let exe = std::env::current_exe().context("cannot determine own executable path")?;
        AutoLaunchBuilder::new()
            .set_app_name("paseo-tray")
            .set_app_path(&exe.to_string_lossy())
            .set_macos_launch_mode(MacOSLaunchMode::LaunchAgent)
            .build()
            .context("configuring launch at login")
    }

    pub fn is_enabled() -> Result<bool> {
        Ok(handle()?.is_enabled()?)
    }

    pub fn is_present() -> Result<bool> {
        is_enabled()
    }

    pub fn set(on: bool) -> Result<()> {
        let handle = handle()?;
        Ok(if on {
            handle.enable()
        } else {
            handle.disable()
        }?)
    }

    /// Whether it was registered: `auto-launch` keeps no other state.
    pub type Saved = bool;

    pub fn save() -> Result<Saved> {
        is_enabled()
    }

    pub fn restore(saved: &Saved) -> Result<()> {
        set(*saved)
    }
}

/// The Windows `Run` value and Task Manager's record of it, over any store of the two, so
/// that its steps, and how each is undone, are tested on every platform.
#[cfg(any(windows, test))]
mod run_entry {
    use anyhow::{Context, Result};

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum Value {
        /// Our command line under `...\CurrentVersion\Run`.
        Run,
        /// Our record under `...\Explorer\StartupApproved\Run`, where Task Manager notes
        /// whether the user turned the entry off.
        Approved,
    }

    pub trait Values {
        fn get(&self, value: Value) -> Result<Option<Vec<u8>>>;
        fn put(&self, value: Value, data: &[u8]) -> Result<()>;
        /// A missing value counts as removed.
        fn remove(&self, value: Value) -> Result<()>;
    }

    /// Task Manager's "enabled" record, as `auto-launch` writes it.
    pub const APPROVED_ENABLED: [u8; 12] = [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    /// Both values as they were.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Saved {
        run: Option<Vec<u8>>,
        approved: Option<Vec<u8>>,
    }

    /// Whether our `Run` value exists, turned off in Task Manager or not.
    pub fn is_present(values: &impl Values) -> Result<bool> {
        Ok(values.get(Value::Run)?.is_some())
    }

    pub fn is_enabled(values: &impl Values) -> Result<bool> {
        if !is_present(values)? {
            return Ok(false);
        }
        // Turned off in Task Manager: the record ends in the time it was turned off
        // (`auto-launch`'s reading of it).
        Ok(match values.get(Value::Approved)? {
            Some(record) if record.len() >= 8 => record[record.len() - 8..].iter().all(|&b| b == 0),
            _ => true,
        })
    }

    /// Registers `command`, turning it on in Task Manager if it has a record there. All
    /// or nothing: if the record cannot be turned on, the `Run` value is put back.
    pub fn enable(values: &impl Values, command: &[u8]) -> Result<()> {
        let (before, approved) = (values.get(Value::Run)?, values.get(Value::Approved)?);
        values
            .put(Value::Run, command)
            .context("writing the Run entry")?;
        if approved.is_some() {
            if let Err(e) = (values.put(Value::Approved, &APPROVED_ENABLED))
                .context("turning the entry on in Task Manager")
            {
                return Err(super::rolled_back(e, put_back(values, Value::Run, &before)));
            }
        }
        Ok(())
    }

    pub fn disable(values: &impl Values) -> Result<()> {
        values.remove(Value::Run).context("removing the Run entry")
    }

    pub fn save(values: &impl Values) -> Result<Saved> {
        Ok(Saved {
            run: values.get(Value::Run)?,
            approved: values.get(Value::Approved)?,
        })
    }

    /// Puts both values back as saved, trying both even if the first fails.
    pub fn restore(values: &impl Values, saved: &Saved) -> Result<()> {
        let run = put_back(values, Value::Run, &saved.run);
        let approved = put_back(values, Value::Approved, &saved.approved);
        run.and(approved)
    }

    fn put_back(values: &impl Values, value: Value, data: &Option<Vec<u8>>) -> Result<()> {
        match data {
            Some(data) => values.put(value, data),
            None => values.remove(value),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use anyhow::ensure;
        use std::{cell::RefCell, collections::HashMap};

        /// Both values in memory, with steps that fail where told to.
        #[derive(Default)]
        struct Fake {
            values: RefCell<HashMap<Value, Vec<u8>>>,
            fail_put: Option<Value>,
            fail_remove: bool,
        }

        impl Values for Fake {
            fn get(&self, value: Value) -> Result<Option<Vec<u8>>> {
                Ok(self.values.borrow().get(&value).cloned())
            }

            fn put(&self, value: Value, data: &[u8]) -> Result<()> {
                ensure!(self.fail_put != Some(value), "cannot write");
                self.values.borrow_mut().insert(value, data.to_vec());
                Ok(())
            }

            fn remove(&self, value: Value) -> Result<()> {
                ensure!(!self.fail_remove, "cannot remove");
                self.values.borrow_mut().remove(&value);
                Ok(())
            }
        }

        /// Turned off in Task Manager: a nonzero time at the end.
        const TURNED_OFF: [u8; 12] = [3, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];

        fn with(run: Option<&[u8]>, approved: Option<&[u8]>) -> Fake {
            let fake = Fake::default();
            for (value, data) in [(Value::Run, run), (Value::Approved, approved)] {
                if let Some(data) = data {
                    fake.values.borrow_mut().insert(value, data.to_vec());
                }
            }
            fake
        }

        fn values(fake: &Fake) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
            let values = fake.values.borrow();
            (
                values.get(&Value::Run).cloned(),
                values.get(&Value::Approved).cloned(),
            )
        }

        #[test]
        fn an_entry_turned_off_in_task_manager_is_present_but_not_enabled() {
            let fake = with(Some(b"old"), Some(&TURNED_OFF));
            assert!(is_present(&fake).unwrap());
            assert!(!is_enabled(&fake).unwrap());
            enable(&fake, b"new").unwrap();
            assert!(is_enabled(&fake).unwrap());
            assert_eq!(
                values(&fake),
                (Some(b"new".to_vec()), Some(APPROVED_ENABLED.to_vec()))
            );
            disable(&fake).unwrap();
            assert!(!is_present(&fake).unwrap());
            assert_eq!(values(&fake).1, Some(APPROVED_ENABLED.to_vec()));
            assert!(!is_enabled(&with(None, None)).unwrap());
            assert!(is_enabled(&with(Some(b"old"), None)).unwrap());
        }

        /// If the Task Manager record cannot be turned on, the `Run` value goes back as
        /// it was, absent or not, and a failure to put it back is reported too.
        #[test]
        fn a_failure_after_the_run_write_puts_the_run_value_back() {
            for before in [None, Some(&b"old"[..])] {
                let fake = Fake {
                    fail_put: Some(Value::Approved),
                    ..with(before, Some(&TURNED_OFF))
                };
                let error = format!("{:#}", enable(&fake, b"new").unwrap_err());
                assert_eq!(error, "turning the entry on in Task Manager: cannot write");
                assert_eq!(
                    values(&fake),
                    (before.map(<[u8]>::to_vec), Some(TURNED_OFF.to_vec()))
                );
            }
            let fake = Fake {
                fail_put: Some(Value::Approved),
                fail_remove: true,
                ..with(None, Some(&TURNED_OFF))
            };
            let error = format!("{:#}", enable(&fake, b"new").unwrap_err());
            assert!(error.ends_with("undoing the earlier step also failed: cannot remove"));
        }

        #[test]
        fn saved_values_are_put_back_exactly() {
            for (run, approved) in [
                (Some(&b"old"[..]), Some(&TURNED_OFF[..])),
                (Some(b"old"), None),
                (None, Some(&TURNED_OFF)),
                (None, None),
            ] {
                let fake = with(run, approved);
                let saved = save(&fake).unwrap();
                enable(&fake, b"new").unwrap();
                restore(&fake, &saved).unwrap();
                assert_eq!(values(&fake), values(&with(run, approved)));
                disable(&fake).unwrap();
                restore(&fake, &saved).unwrap();
                assert_eq!(values(&fake), values(&with(run, approved)));
            }
        }
    }
}

/// The current user's `Run` value, and nothing else: `auto-launch` also reads and deletes
/// the all-users (HKLM) value, which this per-user tray must not touch.
#[cfg(windows)]
mod user {
    use super::run_entry::{self, Value, Values};
    use anyhow::{Context, Result};
    use windows::{
        core::{w, PCWSTR},
        Win32::{
            Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, WIN32_ERROR},
            System::Registry::{
                RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_BINARY,
                REG_ROUTINE_FLAGS, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
            },
        },
    };

    const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    /// Where Task Manager records startup entries the user turned off.
    const APPROVED: PCWSTR =
        w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");
    const NAME: PCWSTR = w!("paseo-tray");

    pub use super::run_entry::Saved;

    /// The two values in this user's registry.
    struct Registry;

    impl Values for Registry {
        fn get(&self, value: Value) -> Result<Option<Vec<u8>>> {
            match value {
                Value::Run => read(RUN, RRF_RT_REG_SZ),
                Value::Approved => read(APPROVED, RRF_RT_REG_BINARY),
            }
        }

        fn put(&self, value: Value, data: &[u8]) -> Result<()> {
            match value {
                Value::Run => write(RUN, REG_SZ, data),
                Value::Approved => write(APPROVED, REG_BINARY, data),
            }
        }

        fn remove(&self, value: Value) -> Result<()> {
            let key = match value {
                Value::Run => RUN,
                Value::Approved => APPROVED,
            };
            // SAFETY: static NUL-terminated names.
            let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, NAME) };
            Ok(missing_ok(status)?)
        }
    }

    pub fn is_present() -> Result<bool> {
        run_entry::is_present(&Registry)
    }

    pub fn is_enabled() -> Result<bool> {
        run_entry::is_enabled(&Registry)
    }

    pub fn set(on: bool) -> Result<()> {
        if !on {
            return run_entry::disable(&Registry);
        }
        let exe = std::env::current_exe().context("cannot determine own executable path")?;
        // Read as a command line, so quoted (Windows paths cannot contain `"`). A `REG_SZ`
        // holds UTF-16 with its terminator.
        let command: Vec<u8> = (super::quoted(&exe).encode_utf16().chain([0]))
            .flat_map(u16::to_le_bytes)
            .collect();
        run_entry::enable(&Registry, &command)
    }

    pub fn save() -> Result<Saved> {
        run_entry::save(&Registry)
    }

    pub fn restore(saved: &Saved) -> Result<()> {
        run_entry::restore(&Registry, saved)
    }

    /// Success, where a missing key or value counts as one.
    fn missing_ok(status: WIN32_ERROR) -> windows::core::Result<()> {
        if status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            status.ok()
        }
    }

    /// Our value under `key` in HKCU, if there is one.
    fn read(key: PCWSTR, kind: REG_ROUTINE_FLAGS) -> Result<Option<Vec<u8>>> {
        loop {
            let mut size = 0u32;
            // SAFETY: static names; a size query with no buffer.
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    key,
                    NAME,
                    kind,
                    None,
                    None,
                    Some(&mut size),
                )
            };
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            status.ok()?;
            let mut data = vec![0u8; size as usize];
            // SAFETY: as above, and the buffer holds `size` bytes.
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    key,
                    NAME,
                    kind,
                    None,
                    Some(data.as_mut_ptr().cast()),
                    Some(&mut size),
                )
            };
            match status {
                ERROR_FILE_NOT_FOUND => return Ok(None),
                // Grew in between: ask again.
                ERROR_MORE_DATA => continue,
                status => status.ok()?,
            }
            data.truncate(size as usize);
            return Ok(Some(data));
        }
    }

    fn write(key: PCWSTR, kind: REG_VALUE_TYPE, data: &[u8]) -> Result<()> {
        let len = u32::try_from(data.len())?;
        // SAFETY: static names and a buffer of the length given.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key,
                NAME,
                kind.0,
                Some(data.as_ptr().cast()),
                len,
            )
        };
        Ok(status.ok()?)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Writes and removes this user's real `paseo-tray` Run value, so run it only where
        /// there is none: `PASEO_TRAY_TEST_RUN_KEY=1 cargo test -- --ignored autostart::user`.
        #[test]
        #[ignore]
        fn interop_the_run_value_round_trips() {
            if std::env::var_os("PASEO_TRAY_TEST_RUN_KEY").is_none() {
                eprintln!("skipped: set PASEO_TRAY_TEST_RUN_KEY=1 to touch the Run key");
                return;
            }
            assert!(
                read(RUN, RRF_RT_REG_SZ).unwrap().is_none(),
                "already registered"
            );
            set(true).unwrap();
            assert!(is_enabled().unwrap());
            let value = read(RUN, RRF_RT_REG_SZ).unwrap().unwrap();
            let text: Vec<u16> = value
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| u16::from_le_bytes(b))
                .take_while(|&c| c != 0)
                .collect();
            let exe = std::env::current_exe().unwrap();
            assert_eq!(
                String::from_utf16(&text).unwrap(),
                super::super::quoted(&exe)
            );
            set(false).unwrap();
            assert!(!is_enabled().unwrap());
            set(false).unwrap();
        }
    }
}

/// A Task Scheduler definition that starts `exe` elevated (where the user can be) when the
/// user `user_sid` logs on, in their session, at normal priority (tasks default to below
/// normal, which the daemon would inherit), on battery too, and without a time limit.
#[cfg(any(windows, test))]
fn task_xml(user_sid: &str, exe: &Path) -> String {
    let user = xml_escape(user_sid);
    let command = xml_escape(&quoted(exe));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Starts the Paseo tray as administrator at login.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
    </Exec>
  </Actions>
</Task>
"#
    )
}

/// Quoted, for the Windows places that read a command line (`Run`, a task's `Command`).
#[cfg(any(windows, test))]
fn quoted(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

#[cfg(any(windows, test))]
fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            c => escaped.push(c),
        }
    }
    escaped
}

#[cfg(not(windows))]
mod admin {
    use anyhow::{bail, Result};

    pub fn exists() -> Result<bool> {
        Ok(false)
    }

    pub fn create() -> Result<()> {
        bail!("launching as administrator is not supported here")
    }

    pub fn delete() -> Result<()> {
        Ok(())
    }
}

/// The administrator task, through `schtasks`: run directly when the tray is already
/// elevated, otherwise through a UAC prompt.
#[cfg(windows)]
mod admin {
    use anyhow::{bail, ensure, Context, Result};
    use std::{
        ffi::{OsStr, OsString},
        fs::{self, File, OpenOptions},
        io::{ErrorKind, Read, Write},
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::OpenOptionsExt,
            process::CommandExt,
        },
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::atomic::{AtomicU32, Ordering},
    };
    use windows::{
        core::{w, Error, Owned, HSTRING, PCWSTR, PWSTR},
        Win32::{
            Foundation::{ERROR_CANCELLED, HANDLE, HLOCAL, WAIT_OBJECT_0, WIN32_ERROR},
            Security::{
                Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenElevation,
                TokenUser, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
            },
            Storage::FileSystem::FILE_SHARE_READ,
            System::{
                Com::{
                    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
                    COINIT_DISABLE_OLE1DDE,
                },
                SystemInformation::GetSystemDirectoryW,
                Threading::{
                    GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject,
                    CREATE_NO_WINDOW, INFINITE,
                },
            },
            UI::{
                Shell::{
                    ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
                },
                WindowsAndMessaging::SW_HIDE,
            },
        },
    };

    /// One task per user, named after their SID: tasks share one folder, and another
    /// user's task must never be taken for, replaced by or deleted as this user's.
    fn task_name() -> Result<String> {
        Ok(format!("paseo-tray-{}", user_sid()?))
    }

    /// Whether this user's task exists. `schtasks /Query /TN <name>` fails alike for a
    /// missing task and a failed query, so the root folder is listed instead: a listing
    /// either succeeds and settles it, or fails. A user's own tasks are listed without
    /// elevation, even one that runs elevated.
    pub fn exists() -> Result<bool> {
        let row = format!("\"\\{}\",", task_name()?);
        let out = Command::new(schtasks()?)
            .args(["/Query", "/TN", "\\", "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context("listing scheduled tasks")?;
        ensure!(
            out.status.success(),
            "listing scheduled tasks failed ({})",
            out.status
        );
        // Task names are ASCII here, whatever the console code page.
        let listing = String::from_utf8_lossy(&out.stdout);
        Ok(listing.lines().any(|line| line.starts_with(&row)))
    }

    pub fn create() -> Result<()> {
        let exe = std::env::current_exe().context("cannot determine own executable path")?;
        let xml = super::task_xml(&user_sid()?, &exe);
        let definition = Definition::write(&xml)?;
        let name = task_name()?;
        run_elevated(&[
            "/Create".as_ref(),
            "/TN".as_ref(),
            name.as_ref(),
            "/XML".as_ref(),
            definition.path.as_os_str(),
            "/F".as_ref(),
        ])
        .context("creating the administrator logon task")
    }

    /// Users may delete their own task, even one that runs elevated, so the UAC prompt is
    /// only the fallback.
    pub fn delete() -> Result<()> {
        let name = task_name()?;
        let args: [&OsStr; 4] = [
            "/Delete".as_ref(),
            "/TN".as_ref(),
            name.as_ref(),
            "/F".as_ref(),
        ];
        run(&args)
            .or_else(|_| run_elevated(&args))
            .context("deleting the administrator logon task")
    }

    /// From the system directory, never `PATH`: it may run elevated.
    fn schtasks() -> Result<PathBuf> {
        let mut buffer = [0u16; 260];
        // SAFETY: the bindings pass the buffer's own length.
        let len = unsafe { GetSystemDirectoryW(Some(&mut buffer)) };
        ensure!(
            len > 0 && (len as usize) < buffer.len(),
            "cannot find the system directory"
        );
        Ok(PathBuf::from(OsString::from_wide(&buffer[..len as usize])).join("schtasks.exe"))
    }

    /// `schtasks` with this process's rights.
    fn run(args: &[&OsStr]) -> Result<()> {
        let out = Command::new(schtasks()?)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::null())
            .output()
            .context("running schtasks")?;
        // Its messages are in the console code page, so they may not survive as UTF-8.
        ensure!(
            out.status.success(),
            "schtasks failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    /// `schtasks` with administrator rights: directly if this process has them, otherwise
    /// through the UAC prompt.
    fn run_elevated(args: &[&OsStr]) -> Result<()> {
        if elevated() {
            return run(args);
        }
        let code = run_as_administrator(&schtasks()?, &command_line(args))?;
        ensure!(code == 0, "schtasks failed (exit code {code})");
        Ok(())
    }

    /// Parameters for `ShellExecuteExW`, which takes one string. Only quoting is needed:
    /// none of the arguments holds a `"` or ends in a backslash.
    fn command_line(args: &[&OsStr]) -> OsString {
        let mut line = OsString::new();
        for (i, arg) in args.iter().enumerate() {
            if i > 0 {
                line.push(" ");
            }
            let bare = !arg.is_empty()
                && !arg
                    .encode_wide()
                    .any(|c| c == ' ' as u16 || c == '\t' as u16);
            if bare {
                line.push(arg);
            } else {
                line.push("\"");
                line.push(arg);
                line.push("\"");
            }
        }
        line
    }

    /// Runs `program` through the UAC prompt, hidden, and waits for its exit code.
    fn run_as_administrator(program: &Path, parameters: &OsStr) -> Result<u32> {
        let (file, parameters) = (HSTRING::from(program), HSTRING::from(parameters));
        // Shell execution may go through COM, which wants this thread initialised.
        // SAFETY: balanced below; a failure (another apartment model) is tolerated.
        let com =
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
                .is_ok();
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(parameters.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        // SAFETY: `info` and the strings it points to outlive the call. The error, if any,
        // is captured before `CoUninitialize` can overwrite it.
        let started = unsafe { ShellExecuteExW(&mut info) };
        if com {
            // SAFETY: pairs the successful `CoInitializeEx` above.
            unsafe { CoUninitialize() };
        }
        if let Err(error) = started {
            if WIN32_ERROR::from_error(&error) == Some(ERROR_CANCELLED) {
                bail!("the administrator prompt was declined");
            }
            return Err(error).context("asking for administrator rights");
        }
        ensure!(
            !info.hProcess.is_invalid(),
            "the elevated process was not started"
        );
        // SAFETY: `SEE_MASK_NOCLOSEPROCESS` hands the process handle to us.
        let process = unsafe { Owned::new(info.hProcess) };
        // SAFETY: a handle we own, open until the end of this function.
        if unsafe { WaitForSingleObject(*process, INFINITE) } != WAIT_OBJECT_0 {
            return Err(Error::from_thread()).context("waiting for the elevated process");
        }
        let mut code = 0;
        // SAFETY: as above; the process has exited.
        unsafe { GetExitCodeProcess(*process, &mut code) }
            .context("reading the exit code of the elevated process")?;
        Ok(code)
    }

    /// The task definition, in a temporary file that stays open, readable but not
    /// writable by others, until the elevated `schtasks` has read it.
    struct Definition {
        path: PathBuf,
        lock: Option<File>,
    }

    impl Definition {
        fn write(xml: &str) -> Result<Definition> {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            // UTF-16 with a byte order mark, as its declaration says.
            let bytes: Vec<u8> = std::iter::once(0xFEFF)
                .chain(xml.encode_utf16())
                .flat_map(u16::to_le_bytes)
                .collect();
            // A fresh name that only this call creates, so only this call removes it; a
            // name left behind (a crash, a reused pid) is skipped, never deleted.
            let (path, file) = (0..64)
                .find_map(|_| {
                    let path = std::env::temp_dir().join(format!(
                        "paseo-tray-task-{}-{}.xml",
                        std::process::id(),
                        NEXT.fetch_add(1, Ordering::Relaxed)
                    ));
                    match OpenOptions::new().write(true).create_new(true).open(&path) {
                        Err(e) if e.kind() == ErrorKind::AlreadyExists => None,
                        file => Some((path, file)),
                    }
                })
                .context("no free name for the task definition")?;
            let mut file = file.with_context(|| format!("creating {}", path.display()))?;
            // Ours from here: dropping it removes the file, whatever fails next.
            let mut definition = Definition { path, lock: None };
            file.write_all(&bytes)
                .with_context(|| format!("writing {}", definition.path.display()))?;
            drop(file);
            let mut lock = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(&definition.path)
                .with_context(|| format!("locking {}", definition.path.display()))?;
            let mut read = Vec::new();
            lock.read_to_end(&mut read)?;
            ensure!(
                read == bytes,
                "the task definition was changed while being written"
            );
            definition.lock = Some(lock);
            Ok(definition)
        }
    }

    impl Drop for Definition {
        fn drop(&mut self) {
            // Closed first: a delete-on-close lock would make `schtasks` share deletion.
            drop(self.lock.take());
            let _ = fs::remove_file(&self.path);
        }
    }

    /// Whether this process already runs with administrator rights.
    fn elevated() -> bool {
        let Ok(token) = token() else {
            return false;
        };
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0;
        // SAFETY: the buffer is a `TOKEN_ELEVATION` of the size given.
        let queried = unsafe {
            GetTokenInformation(
                *token,
                TokenElevation,
                Some((&raw mut elevation).cast()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut len,
            )
        };
        queried.is_ok() && elevation.TokenIsElevated != 0
    }

    /// The SID of the user this process runs as, e.g. `S-1-5-21-…`.
    fn user_sid() -> Result<String> {
        let token = token().context("opening the process token")?;
        let mut len = 0;
        // SAFETY: a size query with no buffer, which fails reporting the size needed.
        let _ = unsafe { GetTokenInformation(*token, TokenUser, None, 0, &mut len) };
        ensure!(len > 0, "querying the process user");
        // `u64`s, so the buffer is aligned for `TOKEN_USER`.
        let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: the buffer holds at least `len` bytes.
        unsafe {
            GetTokenInformation(
                *token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                len,
                &mut len,
            )
        }
        .context("querying the process user")?;
        // SAFETY: filled in by `GetTokenInformation` above, and aligned.
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        let mut text = PWSTR::null();
        // SAFETY: a valid SID in, a string out.
        unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) }
            .context("formatting the user's SID")?;
        // SAFETY: allocated for us by `ConvertSidToStringSidW`, to be freed with `LocalFree`.
        let _free = unsafe { Owned::new(HLOCAL(text.0.cast())) };
        // SAFETY: NUL-terminated, and alive until `_free` drops.
        unsafe { text.to_string() }.context("formatting the user's SID")
    }

    /// This process's access token, for queries.
    fn token() -> windows::core::Result<Owned<HANDLE>> {
        let mut token = HANDLE::default();
        // SAFETY: the current-process pseudo-handle needs no closing.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }?;
        // SAFETY: a fresh handle, ours alone.
        Ok(unsafe { Owned::new(token) })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Creates and deletes this user's real task, so run it only where there is none,
        /// from an elevated shell: `cargo test -- --ignored autostart::admin`. Covers both
        /// the direct path and `ShellExecuteExW`, which asks nothing when already elevated.
        #[test]
        #[ignore]
        fn interop_the_task_round_trips() {
            if std::env::var_os("PASEO_TRAY_TEST_SCHTASKS").is_none() {
                eprintln!("skipped: set PASEO_TRAY_TEST_SCHTASKS=1 to touch Task Scheduler");
                return;
            }
            assert!(elevated(), "needs an elevated shell");
            let task = task_name().unwrap();
            assert!(!exists().unwrap(), "{task} already exists");
            create().unwrap();
            assert!(exists().unwrap());
            let program = schtasks().unwrap();
            let out = Command::new(&program)
                .args(["/Query", "/TN", &task, "/XML"])
                .output()
                .unwrap();
            let xml = String::from_utf8_lossy(&out.stdout);
            let exe = std::env::current_exe().unwrap();
            assert!(
                xml.contains("<RunLevel>HighestAvailable</RunLevel>"),
                "{xml}"
            );
            assert!(
                xml.contains(&format!("<Command>\"{}\"</Command>", exe.display())),
                "{xml}"
            );
            assert!(
                xml.contains(&format!("<UserId>{}</UserId>", user_sid().unwrap())),
                "{xml}"
            );
            delete().unwrap();
            assert!(!exists().unwrap());

            let definition =
                Definition::write(&crate::autostart::task_xml(&user_sid().unwrap(), &exe)).unwrap();
            let path = definition.path.as_os_str();
            let create: [&OsStr; 6] = [
                "/Create".as_ref(),
                "/TN".as_ref(),
                task.as_ref(),
                "/XML".as_ref(),
                path,
                "/F".as_ref(),
            ];
            assert_eq!(
                run_as_administrator(&program, &command_line(&create)).unwrap(),
                0
            );
            drop(definition);
            assert!(exists().unwrap());
            let delete: [&OsStr; 4] = [
                "/Delete".as_ref(),
                "/TN".as_ref(),
                task.as_ref(),
                "/F".as_ref(),
            ];
            assert_eq!(
                run_as_administrator(&program, &command_line(&delete)).unwrap(),
                0
            );
            assert!(!exists().unwrap());
            assert_ne!(
                run_as_administrator(&program, &command_line(&delete)).unwrap(),
                0,
                "already gone"
            );
        }

        #[test]
        fn parameters_are_quoted_where_they_need_it() {
            let args: [&OsStr; 4] = [
                "/XML".as_ref(),
                r"C:\Users\A B\t.xml".as_ref(),
                "".as_ref(),
                "/F".as_ref(),
            ];
            assert_eq!(command_line(&args), r#"/XML "C:\Users\A B\t.xml" "" /F"#);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines_quote_the_path() {
        let exe = Path::new(r"C:\Program Files\paseo-tray\paseo-tray.exe");
        assert_eq!(
            quoted(exe),
            r#""C:\Program Files\paseo-tray\paseo-tray.exe""#
        );
    }

    /// A registration that records what is asked of it and fails where told to.
    #[derive(Default)]
    struct Fake {
        on: std::cell::Cell<bool>,
        /// Present but launching nothing, as a `Run` value turned off in Task Manager.
        disabled: std::cell::Cell<bool>,
        fail_query: bool,
        fail_on: bool,
        fail_off: bool,
    }

    impl Registration for Fake {
        fn registered(&self) -> Result<bool> {
            ensure!(!self.fail_query, "query failed");
            Ok(self.on.get() && !self.disabled.get())
        }

        fn present(&self) -> Result<bool> {
            ensure!(!self.fail_query, "query failed");
            Ok(self.on.get())
        }

        fn register(&self, on: bool) -> Result<()> {
            ensure!(!(on && self.fail_on), "declined");
            ensure!(!(!on && self.fail_off), "cannot remove");
            self.on.set(on);
            self.disabled.set(false);
            Ok(())
        }
    }

    impl Restorable for Fake {
        type Saved = (bool, bool);

        fn save(&self) -> Result<(bool, bool)> {
            ensure!(!self.fail_query, "query failed");
            Ok((self.on.get(), self.disabled.get()))
        }

        fn restore(&self, &(on, disabled): &(bool, bool)) -> Result<()> {
            ensure!(!(on && self.fail_on), "declined");
            ensure!(!(!on && self.fail_off), "cannot remove");
            self.on.set(on);
            self.disabled.set(disabled);
            Ok(())
        }
    }

    fn disabled() -> Fake {
        Fake {
            disabled: true.into(),
            ..fake(true)
        }
    }

    fn fake(on: bool) -> Fake {
        Fake {
            on: on.into(),
            ..Fake::default()
        }
    }

    fn state(task: &Fake, user: &Fake) -> (bool, bool) {
        (task.on.get(), user.on.get())
    }

    #[test]
    fn transitions_leave_exactly_the_chosen_registration() {
        use LaunchAtLogin::*;
        for from in [(false, false), (false, true), (true, false), (true, true)] {
            for (mode, expected) in [
                (Off, (false, false)),
                (User, (false, true)),
                (Admin, (true, false)),
            ] {
                let (task, user) = (fake(from.0), fake(from.1));
                transition(&task, &user, mode).unwrap();
                assert_eq!(state(&task, &user), expected, "{from:?} -> {mode:?}");
            }
        }
    }

    /// A declined UAC prompt, or any other failed step, leaves the previous mode.
    #[test]
    fn failed_transitions_change_nothing() {
        use LaunchAtLogin::*;
        // User -> Admin: creating the task is declined.
        let (task, user) = (
            Fake {
                fail_on: true,
                ..fake(false)
            },
            fake(true),
        );
        assert!(transition(&task, &user, Admin).is_err());
        assert_eq!(state(&task, &user), (false, true));
        // User -> Admin: the user entry cannot be removed, so the new task goes again.
        let (task, user) = (
            fake(false),
            Fake {
                fail_off: true,
                ..fake(true)
            },
        );
        assert!(transition(&task, &user, Admin).is_err());
        assert_eq!(state(&task, &user), (false, true));
        // Admin -> User: deleting the task fails, so the new user entry goes again.
        let (task, user) = (
            Fake {
                fail_off: true,
                ..fake(true)
            },
            fake(false),
        );
        assert!(transition(&task, &user, User).is_err());
        assert_eq!(state(&task, &user), (true, false));
        // Admin -> Off: deleting the task fails.
        let (task, user) = (
            Fake {
                fail_off: true,
                ..fake(true)
            },
            fake(false),
        );
        assert!(transition(&task, &user, Off).is_err());
        assert_eq!(state(&task, &user), (true, false));
        // Both left over -> Off: the task stays, and so does the user entry.
        let (task, user) = (
            Fake {
                fail_off: true,
                ..fake(true)
            },
            fake(true),
        );
        assert!(transition(&task, &user, Off).is_err());
        assert_eq!(state(&task, &user), (true, true));
        // An unreadable registration stops everything before it starts.
        let (task, user) = (
            Fake {
                fail_query: true,
                ..fake(true)
            },
            fake(false),
        );
        assert!(transition(&task, &user, User).is_err());
        assert_eq!(state(&task, &user), (true, false));
    }

    /// A user entry turned off in Task Manager launches nothing, but turning it on there
    /// again would: it goes whenever the user entry is not the mode chosen.
    #[test]
    fn a_disabled_user_entry_is_removed_unless_chosen() {
        use LaunchAtLogin::*;
        for (task, mode) in [(false, Admin), (true, Admin), (false, Off), (true, Off)] {
            let (task, user) = (fake(task), disabled());
            transition(&task, &user, mode).unwrap();
            assert!(!user.on.get(), "{mode:?}: removed");
        }
        let (task, user) = (fake(false), disabled());
        transition(&task, &user, User).unwrap();
        assert_eq!(
            (user.on.get(), user.disabled.get()),
            (true, false),
            "enabled"
        );
        // Undone, it is back as it was: present, and still turned off.
        for mode in [User, Off] {
            let (task, user) = (
                Fake {
                    fail_off: true,
                    ..fake(true)
                },
                disabled(),
            );
            assert!(transition(&task, &user, mode).is_err());
            assert!(task.on.get());
            assert_eq!(
                (user.on.get(), user.disabled.get()),
                (true, true),
                "{mode:?}"
            );
        }
    }

    /// A rollback that fails leaves an unexpected mode, so its error is reported with the
    /// error that caused it.
    #[test]
    fn a_failed_rollback_is_reported() {
        use LaunchAtLogin::*;
        // User -> Admin: the user entry stays, and so does the new task.
        let (task, user) = (
            Fake {
                fail_off: true,
                ..fake(false)
            },
            Fake {
                fail_off: true,
                ..fake(true)
            },
        );
        let error = format!("{:#}", transition(&task, &user, Admin).unwrap_err());
        assert_eq!(
            error,
            "cannot remove; undoing the earlier step also failed: cannot remove"
        );
        assert_eq!(state(&task, &user), (true, true));
        // Admin -> Off with a user entry left over: neither the task nor the entry goes
        // back as it was.
        let (task, user) = (
            Fake {
                fail_off: true,
                ..fake(true)
            },
            Fake {
                fail_on: true,
                ..fake(true)
            },
        );
        let error = format!("{:#}", transition(&task, &user, Off).unwrap_err());
        assert_eq!(
            error,
            "cannot remove; undoing the earlier step also failed: declined"
        );
        // A rollback that works says nothing more.
        let (task, user) = (
            Fake {
                fail_off: true,
                ..fake(true)
            },
            fake(true),
        );
        let error = format!("{:#}", transition(&task, &user, Off).unwrap_err());
        assert_eq!(error, "cannot remove");
    }

    #[test]
    fn administrator_is_chosen_only_with_login_and_where_supported() {
        assert_eq!(LaunchAtLogin::from_choices(false, true), LaunchAtLogin::Off);
        assert_eq!(
            LaunchAtLogin::from_choices(false, false),
            LaunchAtLogin::Off
        );
        assert_eq!(
            LaunchAtLogin::from_choices(true, false),
            LaunchAtLogin::User
        );
        let admin = if supports_admin() {
            LaunchAtLogin::Admin
        } else {
            LaunchAtLogin::User
        };
        assert_eq!(LaunchAtLogin::from_choices(true, true), admin);
        assert_eq!(LaunchAtLogin::default(), LaunchAtLogin::Off);
    }

    #[test]
    fn the_task_runs_this_executable_elevated_for_this_user_only() {
        let xml = task_xml(
            "S-1-5-21-1-2-3-1001",
            Path::new(r"C:\Program Files\Tom & Jerry's <tools>\paseo-tray.exe"),
        );
        assert!(xml.contains(
            "<Command>&quot;C:\\Program Files\\Tom &amp; Jerry&apos;s &lt;tools&gt;\\paseo-tray.exe&quot;</Command>"
        ));
        assert_eq!(
            xml.matches("<UserId>S-1-5-21-1-2-3-1001</UserId>").count(),
            2
        );
        for setting in [
            "<RunLevel>HighestAvailable</RunLevel>",
            "<LogonType>InteractiveToken</LogonType>",
            "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            "<StopOnIdleEnd>false</StopOnIdleEnd>",
            "<Priority>5</Priority>",
        ] {
            assert!(xml.contains(setting), "{setting}");
        }
        assert!(!xml.contains("Tom & "), "escaped");
    }
}
