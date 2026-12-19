//! Wakes the poller when a file an observation reads (`home::OBSERVED`: the daemon's lock,
//! its worker's owner endpoint record, config or credential) changes on disk, so starts,
//! stops and config edits made outside the tray show within milliseconds rather than at the
//! next poll.
//!
//! One non-recursive watch on the home directory (files there are replaced by rename, which
//! a per-file watch would lose), through `notify` (inotify on Linux, `ReadDirectoryChangesW`
//! on Windows); events for other files (the daemon's log) are dropped by name before they
//! reach the thread. A burst of events is folded into one check, and a check only counts if
//! a watched file's contents changed: the daemon's lock heartbeat touches `paseo.pid` every
//! 30 s without changing it. Losing the home itself retires the watcher, so the caller
//! re-arms it on whatever directory is there now.

use crate::home;
use anyhow::{ensure, Context, Result};
use notify::{
    event::ModifyKind, Config, Event, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode,
    Watcher as _,
};
use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Both the names events are filtered by and the contents compared, so the two agree.
const WATCHED: [&str; home::OBSERVED.len()] = home::OBSERVED;
/// Events arrive once a write is complete; this only folds a burst (a replace, a start)
/// into one check. Counted from the first event, so a steady stream cannot postpone it.
const SETTLE: Duration = Duration::from_millis(5);

/// What can change a watched file: written and closed, renamed in or out, or deleted.
/// Opens and read-only closes are left out above all, since the check itself reads the
/// files and would otherwise wake itself forever. The home's own removal or move arrives
/// as `REMOVE` or `MODIFY_NAME` on every backend.
#[cfg(target_os = "linux")]
const KINDS: EventKindMask = EventKindMask::ACCESS_CLOSE
    .union(EventKindMask::MODIFY_NAME)
    .union(EventKindMask::REMOVE);
/// Only inotify reports closes; `ReadDirectoryChangesW` and FSEvents show a write as a
/// creation or modification instead.
#[cfg(not(target_os = "linux"))]
const KINDS: EventKindMask = EventKindMask::CREATE
    .union(EventKindMask::MODIFY_DATA)
    .union(EventKindMask::MODIFY_NAME)
    .union(EventKindMask::REMOVE);

enum Message {
    /// A watched file may have changed.
    Changed,
    /// The watch no longer covers the home: it was removed or moved (perhaps replaced at
    /// once), or the backend failed.
    Gone,
    Stop,
}

/// Ends the thread when dropped. Explicit, because `notify` may release its own sender
/// only some time after it is dropped.
struct Stop(Sender<Message>);

impl Drop for Stop {
    fn drop(&mut self) {
        let _ = self.0.send(Message::Stop);
    }
}

pub struct Watcher {
    _stop: Stop,
    _fs: RecommendedWatcher,
    /// Cleared before the final call to `changed`, so the caller re-arms on the wake it
    /// receives rather than finding the old watcher still running.
    running: Arc<AtomicBool>,
    thread: JoinHandle<()>,
    #[cfg(test)]
    checks: Arc<std::sync::atomic::AtomicUsize>,
}

impl Watcher {
    /// Watches the directory `home`, calling `changed` after each burst of events that
    /// changed a watched file, and once more when the watch stops covering `home` (it was
    /// removed, or moved even if replaced at once). Ends when dropped, when `changed` has
    /// reported that, or once `changed` returns false.
    pub fn spawn(home: &Path, changed: impl Fn() -> bool + Send + 'static) -> Result<Watcher> {
        // `notify` would quietly watch a file in its place.
        let metadata =
            fs::metadata(home).with_context(|| format!("watching {}", home.display()))?;
        ensure!(metadata.is_dir(), "{} is not a directory", home.display());
        let (tx, rx) = mpsc::channel();
        let events = tx.clone();
        let root = home.to_path_buf();
        // Classified here, so unrelated traffic (a busy log) never reaches the thread.
        let mut fs_watcher = RecommendedWatcher::new(
            move |event| {
                if let Some(message) = classify(&root, event) {
                    let _ = events.send(message);
                }
            },
            Config::default().with_event_kinds(KINDS),
        )?;
        // `ReadDirectoryChangesW` reports the watched directory's deletion but not its
        // rename, which only its parent sees. Attached first, so a rename at any point
        // after the check below is seen by one of the two.
        #[cfg(windows)]
        if let Some(parent) = home
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs_watcher
                .watch(parent, RecursiveMode::NonRecursive)
                .with_context(|| format!("watching {}", parent.display()))?;
        }
        fs_watcher
            .watch(home, RecursiveMode::NonRecursive)
            .with_context(|| format!("watching {}", home.display()))?;
        // The home may have gone (or been swapped for a file) between the first check and
        // the watch; from here on, its removal is reported.
        ensure!(home.is_dir(), "{} is no longer a directory", home.display());
        let home = home.to_path_buf();
        let running = Arc::new(AtomicBool::new(true));
        #[cfg(test)]
        let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Taken after the watch exists, so no change can slip between the two.
        let mut seen = contents(&home);
        let thread = thread::spawn({
            let running = running.clone();
            #[cfg(test)]
            let checks = checks.clone();
            move || loop {
                let mut gone = match rx.recv() {
                    Ok(Message::Changed) => false,
                    Ok(Message::Gone) => true,
                    Ok(Message::Stop) | Err(_) => return,
                };
                let deadline = Instant::now() + SETTLE;
                while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                    if gone {
                        break;
                    }
                    match rx.recv_timeout(left) {
                        Ok(Message::Changed) => {}
                        Ok(Message::Gone) => gone = true,
                        Ok(Message::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                        Err(RecvTimeoutError::Timeout) => break,
                    }
                }
                // The directory check covers a removal a backend failed to report.
                if gone || !home.is_dir() {
                    running.store(false, Ordering::SeqCst);
                    changed();
                    return;
                }
                #[cfg(test)]
                checks.fetch_add(1, Ordering::SeqCst);
                let now = contents(&home);
                if now != seen {
                    seen = now;
                    if !changed() {
                        running.store(false, Ordering::SeqCst);
                        return;
                    }
                }
            }
        });
        Ok(Watcher {
            _stop: Stop(tx),
            _fs: fs_watcher,
            running,
            thread,
            #[cfg(test)]
            checks,
        })
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst) && !self.thread.is_finished()
    }
}

/// What `event` means for the watch on `home`, if anything. Errors may have ended the
/// watch, and a rescan request means events were lost (the home's own removal among
/// them, perhaps), so both retire the watcher and the caller re-arms on what is there.
fn classify(home: &Path, event: notify::Result<Event>) -> Option<Message> {
    let Ok(event) = event else {
        return Some(Message::Gone);
    };
    if event.need_rescan() {
        return Some(Message::Gone);
    }
    if !KINDS.matches(&event.kind) {
        return None;
    }
    let root_left = matches!(
        event.kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    ) && event.paths.iter().any(|path| same_path(path, home));
    if root_left {
        return Some(Message::Gone);
    }
    event
        .paths
        .iter()
        .any(|path| {
            path.parent().is_some_and(|parent| same_path(parent, home))
                && path.file_name().is_some_and(|name| {
                    WATCHED
                        .iter()
                        .any(|w| same_path(Path::new(name), Path::new(w)))
                })
        })
        .then_some(Message::Changed)
}

/// Whether two paths name the same file as far as the file system is concerned: on
/// Windows names are case-insensitive, and events carry the case on disk, which need not
/// be the case the home was configured with.
#[cfg(windows)]
fn same_path(a: &Path, b: &Path) -> bool {
    let fold = |c: std::path::Component| c.as_os_str().to_string_lossy().to_lowercase();
    a.components().map(fold).eq(b.components().map(fold))
}

#[cfg(not(windows))]
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
}

fn contents(home: &Path) -> [Option<Vec<u8>>; WATCHED.len()] {
    WATCHED.map(|name| fs::read(home.join(name)).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    };

    fn watch(home: &Path) -> (Watcher, mpsc::Receiver<Instant>) {
        let (tx, rx) = mpsc::channel();
        let watcher = Watcher::spawn(home, move || tx.send(Instant::now()).is_ok()).unwrap();
        (watcher, rx)
    }

    #[test]
    fn reports_a_burst_of_changes_once_and_quickly() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let (_watcher, changes) = watch(home);
        let start = Instant::now();
        fs::write(home.join(home::LOCK), "{}").unwrap();
        fs::write(home.join(".config.json.tmp"), "{}").unwrap();
        fs::rename(home.join(".config.json.tmp"), home.join(home::CONFIG)).unwrap();
        let at = changes.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(at - start < Duration::from_millis(500), "{:?}", at - start);
        assert!(changes.recv_timeout(Duration::from_millis(200)).is_err());

        fs::remove_file(home.join(home::LOCK)).unwrap();
        assert!(changes.recv_timeout(Duration::from_secs(2)).is_ok());
    }

    #[test]
    fn ignores_the_lock_heartbeat_and_unrelated_files() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::write(home.join(home::LOCK), "{}").unwrap();
        let (_watcher, changes) = watch(home);
        // What the daemon's heartbeat does: touch the times without changing the contents.
        let lock = fs::OpenOptions::new()
            .write(true)
            .open(home.join(home::LOCK))
            .unwrap();
        lock.set_modified(std::time::SystemTime::now()).unwrap();
        drop(lock);
        fs::write(home.join("daemon.log"), "line").unwrap();
        assert!(changes.recv_timeout(Duration::from_millis(300)).is_err());
    }

    /// The daemon writes its log constantly; those events must not reach the thread at all,
    /// or a busy log would cost a check (and a read of every watched file) per burst.
    #[test]
    fn log_writes_never_run_a_check() {
        use std::io::Write as _;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let path = home.join("daemon.log");
        let (watcher, changes) = watch(home);
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        for line in ["first", "second", "third"] {
            // Appending and rewriting both wake a naive watcher.
            log.write_all(line.as_bytes()).unwrap();
            log.write_all(b"\n").unwrap();
            fs::write(&path, line).unwrap();
        }
        drop(log);
        assert!(changes.recv_timeout(Duration::from_millis(300)).is_err());
        assert_eq!(
            watcher.checks.load(Ordering::SeqCst),
            0,
            "no log write wakes the thread"
        );
    }

    #[test]
    fn a_busy_log_does_not_delay_a_lock_change() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let (_watcher, changes) = watch(home);
        let logging = Arc::new(AtomicBool::new(true));
        let logger = {
            let (home, logging) = (home.to_path_buf(), logging.clone());
            thread::spawn(move || {
                while logging.load(Ordering::SeqCst) {
                    fs::write(home.join("daemon.log"), "line").unwrap();
                }
            })
        };
        thread::sleep(Duration::from_millis(50));
        let start = Instant::now();
        fs::write(home.join(home::LOCK), "{}").unwrap();
        let at = changes.recv_timeout(Duration::from_secs(2));
        logging.store(false, Ordering::SeqCst);
        logger.join().unwrap();
        let at = at.expect("the lock change is reported despite the log");
        assert!(at - start < Duration::from_millis(500), "{:?}", at - start);
    }

    fn wait_until_retired(watcher: &Watcher) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while watcher.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!watcher.is_running());
    }

    #[test]
    fn reports_and_ends_when_the_home_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let (watcher, changes) = watch(tmp.path());
        tmp.close().unwrap();
        assert!(changes.recv_timeout(Duration::from_secs(2)).is_ok());
        wait_until_retired(&watcher);
    }

    /// The old directory may live on elsewhere; the caller must re-arm on the new one.
    #[test]
    fn reports_and_ends_when_the_home_is_moved_and_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir(&home).unwrap();
        let (watcher, changes) = watch(&home);
        fs::rename(&home, tmp.path().join("aside")).unwrap();
        fs::create_dir(&home).unwrap();
        assert!(changes.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(!watcher.is_running(), "retired by the time it reports");
        wait_until_retired(&watcher);
    }

    /// How upstream's worker publishes and withdraws its owner endpoint record: written to
    /// a temporary file and renamed over, then unlinked.
    #[test]
    fn the_worker_owner_endpoint_record_is_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let (_watcher, changes) = watch(home);
        let publish = |text: &str| {
            let temporary = home.join(format!(".{}.1.tmp", home::WORKER_OWNER_ENDPOINT));
            fs::write(&temporary, text).unwrap();
            fs::rename(&temporary, home.join(home::WORKER_OWNER_ENDPOINT)).unwrap();
        };
        publish(r#"{"pid":1}"#);
        assert!(
            changes.recv_timeout(Duration::from_secs(2)).is_ok(),
            "created"
        );
        publish(r#"{"pid":2}"#);
        assert!(
            changes.recv_timeout(Duration::from_secs(2)).is_ok(),
            "replaced"
        );
        publish(r#"{"pid":2}"#);
        assert!(
            changes.recv_timeout(Duration::from_millis(300)).is_err(),
            "replaced by the same contents"
        );
        fs::remove_file(home.join(home::WORKER_OWNER_ENDPOINT)).unwrap();
        assert!(
            changes.recv_timeout(Duration::from_secs(2)).is_ok(),
            "removed"
        );
    }

    /// Reading the files must not count as an event, or the check would wake itself.
    #[test]
    fn checking_does_not_wake_the_check() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::write(home.join(home::LOCK), "{}").unwrap();
        let (watcher, changes) = watch(home);
        fs::write(home.join(home::LOCK), r#"{"pid":1}"#).unwrap();
        assert!(changes.recv_timeout(Duration::from_secs(2)).is_ok());
        thread::sleep(Duration::from_millis(100));
        let checks = watcher.checks.load(Ordering::SeqCst);
        assert!(checks > 0);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(watcher.checks.load(Ordering::SeqCst), checks);
    }

    #[test]
    fn ends_when_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let (watcher, _changes) = watch(home);
        let Watcher {
            _stop, _fs, thread, ..
        } = watcher;
        drop(_stop);
        thread.join().unwrap();
        drop(_fs);
    }

    #[test]
    fn lost_events_retire_the_watcher() {
        use notify::event::Flag;
        let home = Path::new("home");
        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert!(matches!(classify(home, Ok(rescan)), Some(Message::Gone)));
        let failed = Err(notify::Error::generic("backend failed"));
        assert!(matches!(classify(home, failed), Some(Message::Gone)));
    }

    #[test]
    fn events_name_the_home_and_its_files_exactly() {
        let home = Path::new("parent").join("home");
        let event = |kind, path: PathBuf| classify(&home, Ok(Event::new(kind).add_path(path)));
        let renamed = EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::From));
        // inotify reports a write as the close that follows it; the other backends
        // report a data modification.
        #[cfg(target_os = "linux")]
        let written = EventKind::Access(notify::event::AccessKind::Close(
            notify::event::AccessMode::Write,
        ));
        #[cfg(not(target_os = "linux"))]
        let written = EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Any));
        assert!(matches!(event(renamed, home.clone()), Some(Message::Gone)));
        assert!(matches!(
            event(written, home.join(home::LOCK)),
            Some(Message::Changed)
        ));
        assert!(event(written, home.join("daemon.log")).is_none());
        assert!(event(renamed, Path::new("parent").join("sibling")).is_none());
        assert!(event(written, home.join("nested").join(home::LOCK)).is_none());
        let other_case = Path::new("PARENT").join("Home");
        let lock = Path::new("parent").join("home").join("PASEO.PID");
        assert_eq!(
            matches!(event(renamed, other_case), Some(Message::Gone)),
            cfg!(windows)
        );
        assert_eq!(
            matches!(event(written, lock), Some(Message::Changed)),
            cfg!(windows)
        );
    }

    /// Windows paths ignore case: a home configured in another case is still watched, and
    /// its rename (seen through the parent, in the case on disk) still retires the watcher.
    #[cfg(windows)]
    #[test]
    fn a_home_named_in_another_case_is_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir(&home).unwrap();
        let (watcher, changes) = watch(&tmp.path().join("HOME"));
        fs::write(home.join(home::LOCK), "{}").unwrap();
        assert!(changes.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(watcher.is_running());
        fs::rename(&home, tmp.path().join("aside")).unwrap();
        fs::create_dir(&home).unwrap();
        assert!(changes.recv_timeout(Duration::from_secs(2)).is_ok());
        wait_until_retired(&watcher);
    }

    #[test]
    fn only_an_existing_directory_is_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(home::CONFIG);
        fs::write(&file, "{}").unwrap();
        assert!(Watcher::spawn(&file, || true).is_err());
        assert!(Watcher::spawn(&tmp.path().join("missing"), || true).is_err());
    }
}
