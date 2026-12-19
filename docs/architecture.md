# Architecture

The app is a small Elm-style loop around a pure state machine:

```
events ──► state::update (pure) ──► new state + effects ──► effects run ──► more events
```

All behavioural rules (auto-start on the first poll, stopping the daemon on quit, ignoring
commands while busy, applying saved settings) live in `state::update` and are unit-tested
without any UI or `paseo` process.

## Modules

| Module          | Role |
| --------------- | ---- |
| `app.rs`        | Wiring. Owns the tray, dialogs, the current `Cli` and the poller, and runs `Effect`s. Renders by diffing `View`s. `send(Event)` is the only way other threads reach it. |
| `state.rs`      | `AppState`, `Event`, `Effect` and the pure `update`. No I/O. |
| `view.rs`       | `view(&AppState) -> View`: a pure model of what the tray shows and enables. |
| `ui/tray.slint` | Menu layout and wording, bound to `View` fields. Item clicks send an `Action` id. |
| `ui/app.slint`  | The password, pairing and settings dialogs. |
| `dialogs.rs`    | Wires the dialogs. Blocking work runs on threads and returns through `upgrade_in_event_loop`. |
| `daemon.rs`     | `Snapshot` (unavailable, or the config plus stopped/starting/running) and the `Observer` that produces one per poll, keeping its RPC connection between polls. |
| `home.rs`       | Paseo's files in the home: resolution, `config.json`, the `paseo.pid` lock and its liveness, completed from `worker-owner-endpoint.json` after an in-place upgrade, the local credential (read only for the legacy route). Validates them once; the only reader of those files apart from `watch.rs`, which compares their raw bytes. |
| `rpc.rs`        | `Endpoint` (a listen address made connectable), `OwnerEndpoint` (the daemon's private owner IPC), the `Route` between them and the local WebSocket `Connection` (hello, `daemon.get_status`). |
| `pipe.rs`       | Windows only: a named pipe client with connect, read and write timeouts (overlapped I/O), for `rpc.rs`. |
| `session.rs`    | Windows only: a hidden top-level window that turns logoff and shutdown into a graceful quit. |
| `watch.rs`      | `notify` watcher on the home (and, on Windows, its parent, which alone sees the home renamed) that wakes the poller when the contents of a file an observation reads (`home::OBSERVED`) change. |
| `daemon_config.rs` | The table of editable daemon settings, the pure form ⇄ edits logic, saving edits through the CLI with a rollback verified against `config.json`, and the reload report. Add a setting by adding a `FIELDS` row. |
| `fsutil.rs`     | Atomic file replacement used for every file the tray writes: owner-only on Unix; on Windows the file inherits its directory's ACL. |
| `actions.rs`    | The `Action` enum (also the menu-item id), `Dialog`, and `execute` for actions with side effects. |
| `cli.rs`        | The only code that spawns `paseo`, used for commands only. Owns the program path and the resolved home. |
| `password.rs`   | Hashes the daemon password, writes it into the daemon config and has a running daemon reload it. |
| `pairing.rs`    | Fetches the pairing offer and renders its QR code. |
| `config.rs`     | The tray's own settings file, the only persistent state the app owns. |
| `autostart.rs`  | `LaunchAtLogin` (off, user, admin) and its OS registration: `auto-launch` on Linux and macOS; on Windows an HKCU `Run` value (path quoted) or, for admin, a per-user Task Scheduler task. Transitions undo themselves on failure. |
| `icon.rs`       | Composes the logo SVG on a status-coloured square and rasterizes it with `resvg`. `Tone::of(Status)` maps status to icon. |

## Observe locally, act through the CLI

Daemon facts come from paseo's own files and the daemon's local RPC, read by `home.rs`,
`rpc.rs` and `daemon.rs`. They are validated at that boundary and travel inward as typed
values (`Snapshot`, `Daemon`, `State`, `Config`). Anything that cannot be read becomes
`Snapshot::Unavailable(reason)`; there is no second path through the CLI. Commands and
config edits go through `Cli`. See [paseo-integration.md](paseo-integration.md).

## Status has two layers

`Snapshot::status()` is what the last poll observed. `AppState::busy` overlays a transitional
status (starting, stopping, …) while a command runs. Use `AppState::observed()` for
decisions about the daemon and `AppState::status()` only for display.

## Threading

Everything that touches Slint runs on the UI thread. Threads (the poller, the watcher,
command workers, dialog workers) never touch UI objects directly: they call
`app::send(Event)`, or use a `slint::Weak` with `upgrade_in_event_loop`. Anything that
shells out runs via `Effect::Spawn` so the event loop never blocks.

The poller thread owns the `Observer` (and so the daemon connection) and a `Watcher`. It
observes once per wake-up: the interval, a `PollMsg::Now` from the UI or the watcher, or a
`Reconfigure` with new settings, which replaces both. Queued wake-ups are coalesced.

## Rendering

`App::render` computes the `View` after every event and sets only the Slint properties
whose value changed since the last render. (Slint itself ignores a set to an equal value,
so this saves conversions, not D-Bus traffic: an idle tray sends no D-Bus signals either
way.) Icons are rasterized once per `Tone` and cached.

## Adding a menu action

1. Add the `Action` variant (and to `Action::ALL`) in `actions.rs`.
2. Handle it in `state::choose` (state change or dialog) or `actions::execute` (side effect).
3. Add the item in `ui/tray.slint`, plus a `View` field if its visibility or enabled state
   varies.
4. Add a test in `state.rs` for any new behaviour.

## Slint notes

- A `SystemTrayIcon` root exposes none of its builtin properties or callbacks to Rust, so
  `ui/tray.slint` re-exposes them: `status-icon`, `status-tooltip` and `tray-clicked`.
- Menu items cannot show icons on any backend in Slint 1.19 (the Linux backend only passes
  label and enabled), so the status dot is a colour-circle glyph in the label.
- Its `Menu` may use `if` and `for`, but cannot itself sit inside one.
- Menu items are not used as checkboxes; toggles live in the Settings dialog.
