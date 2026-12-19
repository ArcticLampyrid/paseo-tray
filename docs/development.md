# Development

```sh
cargo build
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

CI (`.github/workflows/ci.yml`) runs the last three on every push, on Ubuntu and Windows.
It installs the Slint backend's system libraries on Ubuntu; that package list has not
been exercised yet.

Platform differences are kept behind small `cfg` functions (`home::process_alive`,
`home::uptime`, the socket arms in `rpc.rs`, console hiding in `cli.rs`), Windows-only
modules (`pipe.rs`, `session.rs`, the task half of `autostart.rs`) or a cross-platform
crate (`notify`). Release builds use the Windows GUI subsystem, so they open no console;
debug builds keep one for `eprintln!` diagnostics. Because release builds have no console,
`ctrlc` never hears a Windows logoff or shutdown; `session.rs` keeps a hidden top-level
window (not a message-only one, which broadcasts skip) that answers
`WM_QUERYENDSESSION` and, on `WM_ENDSESSION`, quits the tray as its menu does and holds
the session, with a shutdown block reason, until the event loop is done or 20 s pass.

Requirements are the same as for installing: a Rust toolchain and a system tray. The UI is
compiled from `ui/*.slint` by `build.rs`.

## Test against a scratch daemon, never your real one

The tray starts and stops daemons. Point it at a throwaway home on a different port:

`PASEO_HOME` counts too: if it is set in your shell (it is inside a Paseo agent session),
always pass `--home` or override it.

```sh
paseo daemon config set --home /tmp/paseo-scratch daemon.listen 127.0.0.1:6799

mkdir -p /tmp/cfg/paseo-tray
printf 'home = "/tmp/paseo-scratch"\npoll_interval_secs = 2\n' > /tmp/cfg/paseo-tray/config.toml
XDG_CONFIG_HOME=/tmp/cfg cargo run
```

With the default settings it should start the daemon, and SIGTERM should stop it again and
exit.

On Windows the settings directory comes from the Known Folders API, not an environment
variable, so `cargo run` always reads `%APPDATA%\paseo-tray\config.toml`. Write a scratch
`home` there before running, or restrict yourself to the interop tests below, which take
the home from `PASEO_TRAY_TEST_HOME`.

## Password interoperability tests

Two ignored tests take the scratch home from `PASEO_TRAY_TEST_HOME`. Name them exactly: a
bare `--ignored` would also run the other interop tests, some of which edit the daemon
config.

- `write_password_into_scratch_home` only writes the hash, so a daemon started afterwards
  can be tried against it. On a home without `config.json` it creates paseo's new-home
  config, whose listen address is the default `127.0.0.1:6767`: set `daemon.listen` before
  starting it.
- `a_running_daemon_reloads_the_password` needs a running daemon and expects it to take the
  password live (`Outcome::Live`): the supervisor and worker pids in `paseo daemon status
  --json` stay the same.

```sh
PASEO_TRAY_TEST_HOME=/tmp/paseo-scratch PASEO_TRAY_TEST_PASSWORD=pw \
  cargo test -- --ignored password::interop::a_running_daemon_reloads_the_password
PASEO_PASSWORD=pw paseo --host 127.0.0.1:6799 ls      # accepted
PASEO_PASSWORD=wrong paseo --host 127.0.0.1:6799 ls   # "Incorrect password"
```

`paseo daemon start` ignores `PASEO_PASSWORD` in your shell. To see the override reported,
run the scratch daemon in the foreground with `PASEO_PASSWORD=x paseo daemon run --home
/tmp/paseo-scratch`; the test above then fails with `Overridden`, which is the expected
outcome there.

## Status interoperability test and timing

With a scratch home (daemon running or stopped), an ignored test observes it through the
real files and RPC, then reports per-poll latency and CPU over 1000 polls:

```sh
PASEO_TRAY_TEST_HOME=/tmp/paseo-scratch cargo test --release -- --ignored --nocapture daemon::interop
```

Run it with and without a password (set one with the password test above, then
`paseo daemon restart --home /tmp/paseo-scratch`): since v0.22.0 a password-protected daemon's listener refuses
local clients, so only the owner endpoint route passes. To try the in-place-upgrade route
(`worker-owner-endpoint.json`) without an old supervisor, copy the running scratch home's
`paseo.pid` without `ownerEndpoint`, its `config.json` and `worker-owner-endpoint.json`
into a second scratch directory and point the test at that; without the record it must
report the listener's refusal, with it it must read running. Nothing is written to the
daemon's own home.

## Daemon config interoperability tests

With a daemon running on a scratch home, ignored tests check that the daemon settings
edits are reported correctly (relay and tools apply live; address and WebUI need a
restart), and that a save whose second edit fails its reload (`CONFIG_SAVED_RELOAD_FAILED`,
set off with an unparseable extra listen address) after a first edit went through live is
rolled back, both edits, to the config it had before. Both restore the raw `config.json`
when they end, a panic included, and have the daemon reload it:

```sh
PASEO_TRAY_TEST_HOME=/tmp/paseo-scratch cargo test -- --ignored daemon_config::interop
```

## Launch at login tests (Windows)

An ignored test creates and deletes your real `paseo-tray-<SID>` scheduled task, directly
and through `ShellExecuteExW` (which asks nothing when already elevated). Another writes
and removes your real `paseo-tray` value under the HKCU `Run` key. Run the first from an
elevated shell; run each only where you have no such registration yet:

```sh
PASEO_TRAY_TEST_SCHTASKS=1 cargo test -- --ignored autostart::admin
PASEO_TRAY_TEST_RUN_KEY=1 cargo test -- --ignored autostart::user
```

The UAC prompt itself (an un-elevated tray creating the task) can only be checked by hand.

## Inspecting the tray without looking at it

On Linux the Slint tray is a D-Bus StatusNotifierItem. Its menu, tooltip and icon can be
read with `gdbus` against `org.kde.StatusNotifierItem-<pid>-1` (menu at `/MenuBar`, item
at `/StatusNotifierItem`). Menu items can be clicked by sending
`com.canonical.dbusmenu.Event`, and a left-click is
`org.kde.StatusNotifierItem.Activate`.

## Known limits

- Linux (KDE/Wayland) is the primary platform. Windows passes the test suite and the
  interop tests against a real daemon; its tray and dialogs have not been checked by hand.
  Other platforms may encounter issues.
- Windows logoff and shutdown handling is tested by sending the session messages to the
  tray's window; a real logoff has not been automated. Windows ends every process in the
  session at logoff anyway, so this only makes the daemon's stop graceful, and only if
  it finishes in time.
- On Windows, files the tray replaces (`fsutil`) take the directory's inherited ACL; an
  ACL customised on the old file is not carried over (Unix keeps the old file's mode).
- The CPU figure of the status interop test is only measured on Linux.
- Dialog rendering has not been verified visually in automation. Their logic (validation,
  password hashing and writing, QR rendering, settings mapping) is covered by unit tests.
- The settings file is read at startup; the Settings dialog applies changes live.
