//! Wakes the poller when the daemon's lock, config or credential changes on disk, so starts,
//! stops and config edits made outside the tray show within milliseconds rather than at the
//! next poll.
//!
//! One inotify watch on the home directory (files there are replaced by rename, which a
//! per-file watch would lose); events for other files (the daemon's log) are dropped by name.
//! A burst of events is folded into one check, and a check only counts if a watched file's
//! contents changed: the daemon's lock heartbeat reopens `paseo.pid` for writing every 30 s
//! without changing it.

use crate::home;
use anyhow::{Context, Result};
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    fd::OwnedFd,
    fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
    io::Errno,
    pipe::{pipe_with, PipeFlags},
};
use std::{
    fs,
    mem::MaybeUninit,
    path::Path,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const WATCHED: [&str; 3] = [home::LOCK, home::CONFIG, home::CREDENTIAL];
/// Events arrive once a write is complete; this only folds a burst (a replace, a start)
/// into one check. Counted from the first event, so a steady stream cannot postpone it.
const SETTLE: Duration = Duration::from_millis(5);

pub struct Watcher {
    /// Dropping it closes the pipe, which ends the thread. Close-on-exec, so a `paseo`
    /// child (which may daemonize) cannot inherit it and keep the thread alive.
    _stop: OwnedFd,
    thread: JoinHandle<()>,
}

impl Watcher {
    /// Watches `home`, which must exist, calling `changed` after each burst of events that
    /// changed a watched file, and once more if `home` is removed. Ends when dropped, when
    /// `home` is removed, or once `changed` returns false.
    pub fn spawn(home: &Path, changed: impl Fn() -> bool + Send + 'static) -> Result<Watcher> {
        let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        inotify::add_watch(
            &inotify,
            home,
            WatchFlags::CLOSE_WRITE
                | WatchFlags::MOVED_TO
                | WatchFlags::MOVED_FROM
                | WatchFlags::DELETE
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF
                | WatchFlags::ONLYDIR,
        )
        .with_context(|| format!("watching {}", home.display()))?;
        let (stop, stop_tx) = pipe_with(PipeFlags::CLOEXEC)?;
        let home = home.to_path_buf();
        // Taken after the watch exists, so no change can slip between the two.
        let mut seen = contents(&home);
        let thread = thread::spawn(move || {
            let mut buffer = [MaybeUninit::uninit(); 4096];
            // Reads the pending events: whether any was for a watched file, and whether the
            // home itself went away.
            let mut drain = || {
                let mut events = inotify::Reader::new(&inotify, &mut buffer);
                let (mut relevant, mut gone) = (false, false);
                while let Ok(event) = events.next() {
                    gone |= event
                        .events()
                        .intersects(ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF);
                    relevant |= event.file_name().is_some_and(|name| {
                        WATCHED.iter().any(|w| name.to_bytes() == w.as_bytes())
                    });
                }
                (relevant, gone)
            };
            loop {
                if let Wake::Stop = wait(&inotify, &stop, None) {
                    return;
                }
                let (relevant, mut gone) = drain();
                if relevant && !gone {
                    let deadline = Instant::now() + SETTLE;
                    while let Some(left) = deadline
                        .checked_duration_since(Instant::now())
                        .and_then(|left| Timespec::try_from(left).ok())
                    {
                        match wait(&inotify, &stop, Some(&left)) {
                            Wake::Stop => return,
                            Wake::Quiet => break,
                            Wake::Events => gone |= drain().1,
                        }
                    }
                }
                if gone {
                    changed();
                    return;
                }
                if relevant {
                    let now = contents(&home);
                    if now != seen {
                        seen = now;
                        if !changed() {
                            return;
                        }
                    }
                }
            }
        });
        Ok(Watcher {
            _stop: stop_tx,
            thread,
        })
    }

    pub fn is_running(&self) -> bool {
        !self.thread.is_finished()
    }
}

enum Wake {
    Events,
    Quiet,
    Stop,
}

fn wait(inotify: &OwnedFd, stop: &OwnedFd, timeout: Option<&Timespec>) -> Wake {
    let mut fds = [
        PollFd::new(inotify, PollFlags::IN),
        PollFd::new(stop, PollFlags::IN),
    ];
    match poll(&mut fds, timeout) {
        Ok(_) if !fds[1].revents().is_empty() => Wake::Stop,
        Ok(0) => Wake::Quiet,
        Ok(_) => Wake::Events,
        Err(Errno::INTR) => Wake::Events,
        Err(_) => Wake::Stop,
    }
}

fn contents(home: &Path) -> [Option<Vec<u8>>; 3] {
    WATCHED.map(|name| fs::read(home.join(name)).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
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
        // What the daemon's heartbeat does: open for writing, touch the times, close.
        let lock = fs::OpenOptions::new()
            .write(true)
            .open(home.join(home::LOCK))
            .unwrap();
        lock.set_modified(std::time::SystemTime::now()).unwrap();
        drop(lock);
        fs::write(home.join("daemon.log"), "line").unwrap();
        assert!(changes.recv_timeout(Duration::from_millis(300)).is_err());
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

    #[test]
    fn reports_and_ends_when_the_home_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let (watcher, changes) = watch(tmp.path());
        tmp.close().unwrap();
        assert!(changes.recv_timeout(Duration::from_secs(2)).is_ok());
        let deadline = Instant::now() + Duration::from_secs(2);
        while watcher.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!watcher.is_running());
    }

    #[test]
    fn ends_when_dropped_and_keeps_its_pipe_from_children() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let (watcher, _changes) = watch(home);
        let flags = rustix::io::fcntl_getfd(&watcher._stop).unwrap();
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
        let thread = watcher.thread;
        drop(watcher._stop);
        thread.join().unwrap();
        assert!(Watcher::spawn(&home.join("missing"), || true).is_err());
    }
}
