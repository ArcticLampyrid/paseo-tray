# Architecture

The app is a small Elm-style loop around a pure state machine:

```
events ──► state::update (pure) ──► new state + effects ──► effects run ──► more events
```

All behavioural rules (auto-start on the first poll, stopping the daemon on quit, admitting
one daemon mutation at a time, switching targets, applying saved settings) live in
`state::update` and are unit-tested without any UI or `paseo` process.

## Modules

| Module          | Role |
| --------------- | ---- |
| `app.rs`        | Wiring. Owns the tray, dialogs, the current `Cli` and the poller, and runs `Effect`s. Renders by diffing `View`s. `send(Event)` is the only way other threads reach it. |
| `state.rs`      | `AppState`, `Event`, `Effect` and the pure `update`. No I/O. |
| `view.rs`       | `view(&AppState) -> View`: a pure model of what the tray shows and enables; `status` (the displayed status) and `dialog` (what a dialog shows of the mutation slot). |
| `ui/tray.slint` | Menu layout and wording, bound to `View` fields. Item clicks send an `Action` id. |
| `ui/app.slint`  | The password, pairing and settings dialogs. |
| `dialogs.rs`    | Wires the dialogs, each bound to the `TargetId` it was opened for. They send `Event::Request`s and present outcomes; blocking reads run on threads and return through `upgrade_in_event_loop`. |
| `daemon.rs`     | `Snapshot` (unavailable, or the config plus stopped/starting/running) and the `Observer` that produces one per poll, keeping its RPC connection between polls. |
| `home.rs`       | Paseo's files in the home: resolution, `config.json`, the `paseo.pid` lock and its liveness, completed from `worker-owner-endpoint.json` after an in-place upgrade, the local credential (read only for the legacy route). Validates them once; the only reader of those files apart from `watch.rs`, which compares their raw bytes. |
| `rpc.rs`        | `Endpoint` (a listen address made connectable), `OwnerEndpoint` (the daemon's private owner IPC), the `Route` between them and the local WebSocket `Connection` (hello, `daemon.get_status`). |
| `pipe.rs`       | Windows only: a named pipe client with connect, read and write timeouts (overlapped I/O), for `rpc.rs`. |
| `session.rs`    | Windows only: a hidden top-level window that turns logoff and shutdown into a graceful quit. |
| `watch.rs`      | `notify` watcher on the home (and, on Windows, its parent, which alone sees the home renamed) that wakes the poller when the contents of a file an observation reads (`home::OBSERVED`) change. |
| `daemon_config.rs` | The table of editable daemon settings, the pure form ⇄ edits logic, saving edits through the CLI with a rollback verified against `config.json`, and the reload report. Add a setting by adding a `FIELDS` row. |
| `fsutil.rs`     | Atomic file replacement used for every file the tray writes: a `tempfile` temp file beside the target, created `0o600` on Unix (an existing target's mode is kept; on Windows the file inherits its directory's ACL), synced, then renamed over the target. A failed write removes its own temp file; a crash mid-write can leave one. Symlinks are written through, dangling or relative ones included; a loop fails, and so does a target that only creating its directory made reachable. |
| `actions.rs`    | The `Action` enum (also the menu-item id) and the `Intent` it stands for: a `Dialog`, a `LifecycleCommand` (run as a mutation) or an `External` to open with the system handler. |
| `cli.rs`        | The only code that spawns `paseo`, used for commands only. Owns the program path and the resolved home; a failure paseo reports as JSON is a typed `ReportedError` carrying its `code`. |
| `password.rs`   | `Password` (validated once, redacted `Debug`, not `Clone`); hashes it, writes it into the daemon config and has a running daemon reload it. |
| `pairing.rs`    | Fetches the pairing offer and renders its QR code into a `PreparedOffer` (a link with its QR code, or relay disabled). |
| `config.rs`     | The tray's own settings file, the only persistent state the app owns, and `PollInterval`, validated once. A broken file loads as `Settings::fail_safe` plus the reason. |
| `autostart.rs`  | `LaunchAtLogin` (off, user, admin) and its OS registration: `auto-launch` on Linux and macOS; on Windows an HKCU `Run` value (path quoted) or, for admin, a per-user Task Scheduler task. Transitions undo themselves on failure. |
| `icon.rs`       | Composes the logo SVG on a status-coloured square and rasterizes it with `resvg`. `Tone::of(Status)` maps status to icon. |

## Observe locally, act through the CLI

Daemon facts come from paseo's own files and the daemon's local RPC, read by `home.rs`,
`rpc.rs` and `daemon.rs`. They are validated at that boundary and travel inward as typed
values (`Snapshot`, `Daemon`, `State`, `Config`). Anything that cannot be read becomes
`Snapshot::Unavailable(reason)`; there is no second path through the CLI. Commands and
config edits go through `Cli`. See [paseo-integration.md](paseo-integration.md).

## Targets

A `TargetId` names the daemon the tray looks at: the CLI path and home. Saving settings that
change either issues a new one; everything known of the old target goes with it (snapshot,
pending poll, error), and dialogs bound to it close. Polls, dialog requests and mutation
completions all carry their `TargetId`, as does a dialog's request to open something of
its daemon (`Event::OpenExternal`, such as `config.json`), and `update` drops those of
another target, so a click in a dialog of daemon A cannot act on daemon B.

The switch is refused while a mutation runs or the tray quits: the running command, or the
stop that ends quitting, belongs to the current target. Nothing is saved, and the settings
dialog stays open showing why (`Effect::RefuseSettings`).

## Saving settings

Settings are written before they take effect, so the tray never runs on settings that are
not on disk:

```
dialog ──SaveSettings──► update (records the save) ──PersistSettings──► worker
       ◄──Close/RefuseSettings── update (applies it, or not) ◄──SettingsPersisted──┘
```

- The dialog validates the form (`config::PollInterval` is the one check of the interval,
  for the dialog and `config.toml` alike); `update` admits one save at a time and refuses a
  switch of target as above.
- The worker resolves the CLI and home first and writes `config.toml` (atomically) only if
  that succeeds; a drop guard reports even a panic, so a save cannot stay pending.
- Only then does `update` replace `AppState::settings`, close the dialog and register
  launch at login. On failure nothing changes, and the dialog stays open with the reason.
- While a save that switches the target is written, no mutation starts (`AppState::idle`),
  nor does auto-start: it would belong to the target being left. Quitting waits for any
  save, since it decides whether the daemon is stopped, and which one.
- Opening Settings while a save is written keeps the dialog that holds it, so a failure
  leaves the submitted form there to correct.
- A broken settings file at startup is reported as `AppState::config_error`, apart from
  `last_error` (which the next mutation replaces); a successful save clears it.
- Only what changed reaches the poller: a new target replaces its `Observer` and `Watcher`
  (`Reconfigure`), a new interval alone keeps them (`SetPollInterval`), and the other
  preferences leave it alone.

## Mutations

Every change the tray makes to the daemon or its config is a `state::Mutation`: a
`LifecycleCommand` (start, stop, restart, reload), saving a password, applying daemon
settings, or enabling the relay. They share one slot, `AppState::in_flight`
(`InFlight { target, kind }`), and one path:

```
menu / dialog ──Request──► update (admits it if the slot is free, the target current,
                                   and the tray not quitting)
              ◄─Mutated─── worker ◄──Effect::Mutate── update
```

- The worker (`App::mutate`) reports `Event::Mutated` whatever became of the dialog that
  asked, even if it panicked (a drop guard reports it). A weak handle to the dialog decides
  only whether the outcome is also shown there.
- Only the completion matching `in_flight` releases the slot.
- Dialogs derive "saving…" and whether their buttons are enabled from the slot
  (`view::dialog`), so the UI offers no mutation the reducer would refuse; one queued just
  before the state changed is dropped.
- A password travels inside the `Mutation` from the dialog to the worker and is never kept
  in `AppState`.
- Read-only work stays outside the slot: fetching a pairing offer (tickets make a later
  fetch win), opening the WebUI or log, and registering launch at login, which has its own
  queue (`LaunchSync`). So does saving the tray's own settings, except that one switching
  the target holds the slot off until it is done.

## Observing after a mutation

A clean `paseo` exit says nothing about the daemon: paseo's files and RPC remain the only
source. So a completed mutation sets a barrier and asks for a poll numbered with a new
`Revision`. The poller tags each observation with the newest revision it had received
before the observation began, so a poll already under way when the command finished
cannot clear the barrier. Until one tagged at or after it arrives, `AppState::observed()` is
`None`: decisions (auto-start, the stop on quit, the icon's click) wait, controls stay
disabled, and the status keeps showing the transition (for example "starting…").

Should the poller stop, no such poll can come. `Event::PollerStopped` then makes the
daemon unavailable and clears the barrier, so nothing (a quit least of all) waits forever.
Both ends report it: `App::tell_poller` when a request cannot be delivered, and the
poller's `Inbox` guard when its thread ends, which closes the channel before reporting so a
request cannot slip in unseen.

## Status has two layers

`Snapshot::status()` is what the last poll observed. `view::status` overlays the transition
of the mutation running, or of the finished one not yet observed. Use
`AppState::observed()` for decisions about the daemon and `view::status` only for display.

## Quitting

`Quit` goes from `No` to `Daemon` to `Registration`, then exits. In `Daemon` it waits for the
mutation running and the observation after it, then stops the daemon if `auto_stop_daemon`
is on and the daemon is running or starting. A stop finishing while quitting, the tray's or
the user's, ends the wait whether or not it succeeded, so a failing stop cannot keep the
tray alive. `Daemon` also waits for settings being saved, which may change
`auto_stop_daemon` or the target. In `Registration` it waits for launch at login to be
registered, the mode queued meanwhile included, and for a settings save admitted meanwhile.
Every such worker reports through a drop guard (`Completion`), so even a panic cannot hold
the exit off.

## Threading

Everything that touches Slint runs on the UI thread. Threads (the poller, the watcher,
command workers, dialog workers) never touch UI objects directly: they call
`app::send(Event)`, or use a `slint::Weak` with `upgrade_in_event_loop`. Anything that
shells out or writes a file runs on a worker started by an effect (`Mutate`,
`OpenExternal`, `PersistSettings`) so the event loop never blocks; so does the daemon
settings dialog's first read of `config.json`.

The poller thread owns the `Observer` (and so the daemon connection) and a `Watcher`. It
observes once per wake-up: the interval, a `PollMsg::Wake` from the watcher, a
`PollMsg::Fresh(revision)` from `update`, a `Reconfigure` with a new target, which
replaces both, or a `SetInterval`, which keeps them. Queued wake-ups are coalesced; the
newest revision received is kept for tagging.

## Rendering

`App::render` computes the `View` after every event and sets only the Slint properties
whose value changed since the last render. (Slint itself ignores a set to an equal value,
so this saves conversions, not D-Bus traffic: an idle tray sends no D-Bus signals either
way.) Icons are rasterized once per `Tone` and cached.

## Adding a menu action

1. Add the `Action` variant (and to `Action::ALL`) in `actions.rs`, and map it to an
   `Intent`. A new daemon or config change is a new `Mutation` (and `MutationKind`), run in
   `App::mutate`; anything else read-only is an `External` or a `Dialog`.
2. Handle any new behaviour in `state::update`.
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
