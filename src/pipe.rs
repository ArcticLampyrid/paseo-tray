//! A Windows named pipe client with connect, read and write timeouts, which std lacks: a
//! poll must never hang on a daemon that stopped answering.
//!
//! Overlapped I/O, one operation at a time: start it and, if it is pending, wait on its
//! event for at most the timeout, cancelling it on timeout. The result is always collected
//! with a blocking `GetOverlappedResult`, so the kernel is done with the `OVERLAPPED` and
//! the caller's buffer before `read` or `write` returns.
//!
//! Pipes are named by `rpc::PipeName`, which only validation makes.

use crate::rpc::PipeName;
use std::{
    io::{self, ErrorKind, Read, Write},
    time::{Duration, Instant},
};
use windows::{
    core::{Error, Owned, HSTRING, PCWSTR},
    Win32::{
        Foundation::{
            ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_OPERATION_ABORTED,
            ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0,
            WAIT_TIMEOUT, WIN32_ERROR,
        },
        Storage::FileSystem::{
            CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING,
            SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{
            Pipes::WaitNamedPipeW,
            Threading::{CreateEventW, WaitForSingleObject},
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        },
    },
};

pub struct Pipe {
    handle: Owned<HANDLE>,
    /// Manual-reset, signalled when the operation in flight completes.
    event: Owned<HANDLE>,
    timeout: Duration,
}

// SAFETY: kernel handles are valid on every thread of the process, as std's `OwnedHandle`
// is `Send` for; a `Pipe` owns both of its handles, and no operation outlives a call.
unsafe impl Send for Pipe {}

impl Pipe {
    /// Connects to the pipe `name`, waiting for a free instance until `deadline`.
    pub fn connect(name: &PipeName, deadline: Instant) -> io::Result<Pipe> {
        let path = HSTRING::from(name.as_ref());
        let handle = loop {
            // SAFETY: a NUL-terminated path that outlives the call.
            let opened = unsafe {
                CreateFileW(
                    &path,
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    // The daemon may be anyone's process: let it identify the tray but
                    // never act as it (the tray may run elevated).
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    None,
                )
            };
            match opened {
                // SAFETY: a fresh handle, ours alone.
                Ok(handle) => break unsafe { Owned::new(handle) },
                Err(error) if code(&error) != Some(ERROR_PIPE_BUSY) => return Err(error.into()),
                Err(_) => {}
            }
            // Every instance is serving another client: wait for one, within the deadline.
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            // SAFETY: as above.
            if let Err(error) = unsafe { WaitNamedPipeW(&path, millis(left).max(1)) }.ok() {
                if code(&error) == Some(ERROR_SEM_TIMEOUT) {
                    return Err(ErrorKind::TimedOut.into());
                }
                // The server went away meanwhile; the next open says how.
            }
        };
        // SAFETY: default security, manual reset, unsignalled, unnamed.
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }?;
        Ok(Pipe {
            handle,
            // SAFETY: a fresh handle, ours alone.
            event: unsafe { Owned::new(event) },
            timeout: Duration::from_secs(5),
        })
    }

    /// Applies to each later read and write.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Runs one overlapped operation started by `start` to completion or timeout.
    fn complete(
        &mut self,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> io::Result<usize> {
        let (handle, event) = (*self.handle, *self.event);
        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        // One pointer for every call: the kernel may use the struct until the result is in.
        let pending = &raw mut overlapped;
        // Why a pending operation was cancelled, if it was.
        let mut cancelled: Option<io::Error> = None;
        if let Err(error) = start(handle, pending) {
            match code(&error) {
                Some(ERROR_IO_PENDING) => {
                    // SAFETY: our event, which the operation signals when it completes.
                    match unsafe { WaitForSingleObject(event, millis(self.timeout)) } {
                        WAIT_OBJECT_0 => {}
                        wait => {
                            cancelled = Some(if wait == WAIT_TIMEOUT {
                                ErrorKind::TimedOut.into()
                            } else {
                                Error::from_thread().into()
                            });
                            // SAFETY: cancels only this operation. One that completed
                            // meanwhile fails the call; its result is collected below.
                            let _ = unsafe { CancelIoEx(handle, Some(pending.cast_const())) };
                        }
                    }
                }
                // Completed at once, with more to read: the count is collected below.
                Some(ERROR_MORE_DATA) => {}
                _ => return Err(error.into()),
            }
        }
        // Completed operations return at once; a cancelled one is waited out, so the
        // kernel has released `overlapped` and the buffer.
        let mut transferred = 0;
        // SAFETY: as above.
        let result = unsafe { GetOverlappedResult(handle, pending, &mut transferred, true) };
        let Err(error) = result else {
            // Possibly completed just before the cancellation: the bytes count.
            return Ok(transferred as usize);
        };
        match (code(&error), cancelled) {
            (Some(ERROR_OPERATION_ABORTED), Some(why)) => Err(why),
            // A message longer than the buffer; the rest is read next time.
            (Some(ERROR_MORE_DATA), _) => Ok(transferred as usize),
            _ => Err(error.into()),
        }
    }
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = clamp(buf.len());
        let buf = &mut buf[..len];
        let result = self.complete(|handle, overlapped| {
            // SAFETY: `buf` outlives the operation, which `complete` waits out.
            unsafe { ReadFile(handle, Some(buf), None, Some(overlapped)) }
        });
        match result {
            // The server closed its end: the end of the stream.
            Err(e) if e.raw_os_error() == Some(ERROR_BROKEN_PIPE.0 as i32) => Ok(0),
            result => result,
        }
    }
}

impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let buf = &buf[..clamp(buf.len())];
        self.complete(|handle, overlapped| {
            // SAFETY: `buf` outlives the operation, which `complete` waits out.
            unsafe { WriteFile(handle, Some(buf), None, Some(overlapped)) }
        })
    }

    /// Writes complete into the pipe, so there is nothing to flush.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The Win32 error behind `error`, if it is one.
fn code(error: &Error) -> Option<WIN32_ERROR> {
    WIN32_ERROR::from_error(error)
}

/// What one call may transfer: the bindings pass the length as a `u32`, and panic beyond.
fn clamp(len: usize) -> usize {
    len.min(u32::MAX as usize)
}

/// Rounded up, so a short timeout does not become no wait at all, and kept below
/// `INFINITE` (`u32::MAX`).
fn millis(duration: Duration) -> u32 {
    let millis = duration.as_nanos().div_ceil(1_000_000);
    u32::try_from(millis.min(u128::from(u32::MAX - 1))).unwrap_or(u32::MAX - 1)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::{
        fs::File,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        sync::atomic::{AtomicU32, Ordering},
        thread,
    };
    use windows::Win32::{
        Storage::FileSystem::PIPE_ACCESS_DUPLEX,
        System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_TYPE_BYTE, PIPE_WAIT,
        },
    };

    /// A unique pipe for one test.
    pub fn unique_path() -> PipeName {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        PipeName::parse(&format!(
            "paseo-tray-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
        .unwrap()
    }

    /// A server end of `path` with one instance and small buffers, as a blocking `File`.
    pub fn listen(path: &PipeName) -> File {
        // SAFETY: a NUL-terminated name that outlives the call.
        let handle = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(path.as_ref()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                64,
                64,
                0,
                None,
            )
        };
        assert!(!handle.is_invalid(), "{}", Error::from_thread());
        // SAFETY: a fresh handle, ours alone.
        File::from(unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }

    fn raw(file: &File) -> HANDLE {
        HANDLE(file.as_raw_handle())
    }

    /// Waits for a client on `server`; one already connected counts too.
    pub fn accept(server: &File) {
        // SAFETY: a blocking pipe handle we own. A client that came first fails the call
        // (`ERROR_PIPE_CONNECTED`) but is connected all the same.
        let _ = unsafe { ConnectNamedPipe(raw(server), None) };
    }

    #[test]
    fn timeouts_never_mean_infinite() {
        assert_eq!(millis(Duration::from_micros(1)), 1);
        assert_eq!(
            millis(Duration::from_millis(u64::from(u32::MAX))),
            u32::MAX - 1
        );
        assert_eq!(millis(Duration::MAX), u32::MAX - 1);
    }

    #[test]
    fn transfers_fit_the_bindings() {
        assert_eq!(clamp(16), 16);
        assert_eq!(clamp(usize::MAX), u32::MAX as usize);
    }

    /// Operations that can complete at once must not sit out the timeout.
    #[test]
    fn ready_io_does_not_wait_for_the_timeout() {
        let path = unique_path();
        let server = listen(&path);
        let mut pipe = Pipe::connect(&path, Instant::now() + Duration::from_secs(2)).unwrap();
        accept(&server);
        pipe.set_timeout(Duration::from_millis(1500));
        (&server).write_all(b"ready").unwrap();
        let start = Instant::now();
        let mut buffer = [0u8; 16];
        let n = pipe.read(&mut buffer).unwrap();
        pipe.write_all(b"back").unwrap();
        let elapsed = start.elapsed();
        assert_eq!(&buffer[..n], b"ready");
        assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");
        let mut back = [0u8; 4];
        (&server).read_exact(&mut back).unwrap();
        assert_eq!(&back, b"back");
    }

    #[test]
    fn a_silent_server_times_out_a_read() {
        let path = unique_path();
        let server = listen(&path);
        let mut pipe = Pipe::connect(&path, Instant::now() + Duration::from_secs(2)).unwrap();
        accept(&server);
        pipe.set_timeout(Duration::from_millis(200));
        let start = Instant::now();
        let mut buffer = [0u8; 16];
        let error = pipe.read(&mut buffer).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );

        // Still usable, and nothing from the cancelled read arrives late.
        (&server).write_all(b"hello").unwrap();
        let n = pipe.read(&mut buffer).unwrap();
        assert_eq!(&buffer[..n], b"hello");
        drop(server);
        assert_eq!(
            pipe.read(&mut buffer).unwrap(),
            0,
            "a closed server ends the stream"
        );
    }

    #[test]
    fn a_server_that_does_not_read_times_out_a_write() {
        let path = unique_path();
        let server = listen(&path);
        let mut pipe = Pipe::connect(&path, Instant::now() + Duration::from_secs(2)).unwrap();
        accept(&server);
        pipe.set_timeout(Duration::from_millis(200));
        let start = Instant::now();
        let error = pipe.write_all(&vec![0u8; 1 << 20]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_busy_pipe_times_out_the_connect() {
        let path = unique_path();
        let server = listen(&path);
        let _first = Pipe::connect(&path, Instant::now() + Duration::from_secs(2)).unwrap();
        accept(&server);
        let start = Instant::now();
        let error = Pipe::connect(&path, Instant::now() + Duration::from_millis(300))
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_missing_pipe_fails_at_once() {
        let start = Instant::now();
        let error = Pipe::connect(&unique_path(), Instant::now() + Duration::from_secs(5))
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_free_instance_is_waited_for() {
        let path = unique_path();
        let server = listen(&path);
        let first = Pipe::connect(&path, Instant::now() + Duration::from_secs(2)).unwrap();
        accept(&server);
        // Frees the only instance shortly, as a daemon does between clients.
        let freer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop(first);
            // SAFETY: our server handle.
            unsafe { DisconnectNamedPipe(raw(&server)) }.unwrap();
            accept(&server);
            server
        });
        let second = Pipe::connect(&path, Instant::now() + Duration::from_secs(2));
        let _server = freer.join().unwrap();
        assert!(second.is_ok(), "{:?}", second.err());
    }
}
