# Paseo integration

The tray **observes** the daemon by reading paseo's own files and asking the daemon over
its local WebSocket, and **acts** on it through the `paseo` CLI. The two never overlap:
observation spawns no processes and has no CLI fallback; commands, pairing and config
edits go through the CLI, where paseo owns the behaviour. The password is the one write
done directly (see below).

## The daemon home

`settings.home`, else `$PASEO_HOME`, else `~/.paseo`, with `~` expanded, made absolute
and `.`/`..` folded lexically, as the CLI resolves it with Node's `path.resolve` (upstream
`paseo-home.ts`); the directory need not exist. It is resolved once per
settings change (`Cli::new`) and passed to every command as `--home`, so the tray and the
CLI always agree on the home.

## Reading status

Each observation (`daemon::Observer::observe`) reads, in order:

1. **CLI present.** The configured `paseo` must be an executable file (or one on `PATH`);
   otherwise the tray could not control anything. Checked until found, then trusted until
   the settings change.
2. **`<home>/config.json`** (`home::ConfigDocument`, then `home::Config`): a missing file
   reads as the one paseo writes into a new home (`home::default_config`, upstream
   `DEFAULT_PERSISTED_CONFIG` in `persisted-config.ts`); one leading byte-order mark is
   ignored, as upstream `parseConfigText` does. The root must be a JSON object whose
   `version` is absent or 1. Read: `daemon.listen` (default `127.0.0.1:6767`, upstream
   `DEFAULT_DAEMON_LISTEN`; the first entry of a comma-separated TCP list),
   `daemon.relay.enabled`, `features.webUi.enabled` (default `false`) and `log.file.path`
   (default `daemon.log`, upstream `DEFAULT_DAEMON_LOG_FILENAME`, relative to the home).
   The defaults are constants in `home.rs` that the settings window shares.
   An omitted `daemon.relay.enabled` means **on**: upstream `COMPAT(relayOptInDefault)`
   (`config.ts`, until 2027-01-31) starts a daemon whose config leaves the flag out with
   the relay on. Homes paseo creates say `false`, so a missing file reads as off. An
   explicit `null` is invalid, as paseo's schema has it (the status is unavailable). This is
   what the next start will do; while running, the daemon's own answer (step 4) is shown
   instead.
   `home::ConfigDocument::read` is the one place `config.json` is validated, for every
   consumer (status, settings window, password): unparseable JSON, a root that is not an
   object, a `version` other than 1, a wrong type at one of these keys or at
   `daemon.auth.password` (`null` included; an empty `log.file.path`; a password that is
   not a bcrypt hash, upstream `BcryptHashSchema`), or a non-object on the way to one
   (`daemon.auth` included) is an error, as paseo's schema has it. Unlike paseo the tray
   does not reject unknown keys; the daemon itself reports those when it starts.
3. **`<home>/paseo.pid`** (`home::Lock`, upstream `pid-lock.ts`): JSON
   `{ pid, startedAt, hostname, uid, listen, serverId?, desktopManaged?, heartbeat?,
   ownerEndpoint?, bootId? }`, checked field for field as upstream `parsePidLockInfo` does
   before anything is concluded from the pid: `pid` a positive integer, `hostname` a
   string, `uid` a number, `listen` present (`null` or an address), `serverId` missing,
   `null` or a string, `desktopManaged` missing or a boolean, `heartbeat` missing or
   `true`, `ownerEndpoint` and `bootId` missing or a string. Anything else, a stray `null`
   included, is unrecognised rather than an absent field, so a malformed lock never reads
   as abandoned (**stopped**, which would invite a start). An empty `ownerEndpoint` counts
   as missing, as upstream reads it. `pid` is the
   **supervisor's**; `daemon.get_status` reports the **worker's** `pid`, which differs and
   is never compared with it. Missing means no daemon. The supervisor writes the file in place, so an empty
   or unparseable read is retried twice, 10 ms apart (upstream `readPidLock` retries too);
   still empty then means no daemon, still unparseable is an error. The owner is
   live (upstream `isPidLockOwnerRunning`) if the lock was written during this boot and
   its pid is alive:
   - *This boot*: where both the lock and the system have a boot id (Linux,
     `/proc/sys/kernel/random/boot_id`), they must match. Otherwise (Windows, older
     locks) `startedAt` must not precede the boot instant (now minus uptime, with 5 s
     tolerance; upstream `precedesThisBoot`). An unparseable `startedAt` passes.
   - *Alive*: on Unix `kill(pid, 0)` succeeds or fails with `EPERM`; on Windows, as libuv
     does it, the process can be opened (or access is denied) and has not exited.
   - no live lock: **stopped**
   - live lock, `listen: null`: **starting** (`not_ready` in `paseo daemon status`)
   - live lock with `listen`: **running**, then step 4.

   **The owner endpoint** (paseo v0.22.0 and later, upstream `owner-ipc.ts`) is where the
   daemon admits its owner without any credential: a `0600` unix socket under
   `$XDG_RUNTIME_DIR/paseo/` (or `<tmp>/paseo-<uid>/`) on Unix, a random
   `\\.\pipe\paseo-owner-<hex>` on Windows. It is validated once into
   `rpc::OwnerEndpoint`, which admits only an absolute socket path on Unix and only a full
   local pipe path on Windows: never a TCP address, a URL or a relative path. Anything else
   in the lock is an error (**unavailable**), as is a malformed lock.

   **`<home>/worker-owner-endpoint.json`** (upstream `worker-owner-endpoint.ts`,
   `withWorkerOwnerEndpoint`): after an in-place upgrade, a supervisor up to v0.21.6 keeps
   running and spawns a v0.22.0 worker, but leaves `ownerEndpoint` out of its lock. The
   worker then publishes `{ pid, supervisorPid, serverId, ownerEndpoint, startedAt,
   bootId? }` itself. Only for a live lock with a `listen` and a `serverId` but no
   `ownerEndpoint`, the record is read, and its `ownerEndpoint` used only if
   `supervisorPid` is the lock's `pid`, `serverId` is the lock's, and the worker is live by
   the same rule as the lock's owner (this boot, pid alive; pid 0 and negatives never
   are). A missing, unparseable, mistyped, stale or unrelated record is no record (the
   lock's own route applies); a matching record whose endpoint is not local IPC (empty
   included: upstream uses it verbatim, and fails) is an error, never the listener; an
   unexpected read error is an error. The lock's own `ownerEndpoint` always
   wins.
4. **Local RPC** (`rpc::Connection`), only while running, for the live relay state. The
   route (`rpc::Route`) follows the lock, as in upstream's CLI (`utils/client.ts`):
   - **`Owner`**, when there is an owner endpoint: connect to it (unix socket or named
     pipe, as below). The endpoint itself admits the tray as the owner, so `hello` carries
     no `auth` and `local-credential` is not even read: a stale or malformed one cannot
     break this route. A failure here is reported; the tray never falls back to the
     listener, which on a password-protected v0.22.0 daemon refuses local clients anyway.
   - **`Legacy`**, otherwise (daemons before v0.22.0): connect to the listener and present
     the local credential, as below.

   In both, the shown address (`State::Running`'s endpoint, the WebUI URL) is the lock's
   `listen`, never the owner endpoint.
   - Connect to the owner endpoint, or to the lock's `listen`, parsed once into
     `rpc::Endpoint`: `ws://<host:port>/ws`
     (wildcard hosts become the loopback of their family: `0.0.0.0` → `127.0.0.1`,
     `::` → `::1`; every address a name resolves to is tried within the timeout, each with
     an equal share of what is left, since Windows takes about 2 s to refuse a loopback
     connection; a deadline used up, resolving included, is a timeout), or the socket
     for `/path`, `~path` and `unix://path` (unix sockets, Unix only) and for
     `pipe://path` and `\\.\pipe\name` (named pipes, Windows only; elsewhere a clear
     error). Socket targets are recognised as upstream `parseSocketTarget` does and kept
     as written, as the daemon binds them; an empty one (`unix://`, `pipe://`, `~`) is
     unrecognised, as upstream's client refuses it, and so is a Windows drive path
     (`C:\...`) rather than being read as `host:port` (upstream `parseListenString`).
     A TCP `listen` must be what upstream `formatListenTarget` writes for the bound
     address: a port of ASCII digits from 1 to 65535, and either an IPv6 address in
     brackets (`[::1]:6767`) or a non-empty host with no whitespace, control character
     or URL delimiter (`[ ] : / ? # @`), as in `127.0.0.1:6767` or `localhost:6767`.
     Anything else (`:6767`, `::1:6767`, `[::1:6767`, `[localhost]:6767`,
     `localhost:+6767`, port `0`) is unrecognised rather than guessed at. Known gap: an
     IPv6 zone (`[fe80::1%eth0]`) is unrecognised too, since std cannot connect to a
     named one.
     A pipe target is validated once, when parsed, into a `PipeName`, the only form
     `pipe.rs` accepts: it must name exactly one local pipe, so a name that is empty, `.`
     or `..`, or contains `\`, `/` or NUL is unrecognised. The `\\.\pipe\` and
     `\\?\pipe\` prefixes are matched in any case, as Win32 does (`\\.\PIPE\paseo`), and
     kept as written.
     Named pipes are shown by their full path (`pipe://\\.\pipe\name`), as upstream's CLI
     shows them, even when the config gave only `pipe://name`.
   - Connecting to a socket follows upstream's client (`ws` with `socketPath`): a unix
     socket path starting with `~/` is under the user's home. A pipe path starting with
     `\\.\pipe\` or `\\?\pipe\` is opened as written; upstream passes any other to Node
     as is, which can neither bind nor reach it, so the tray puts a bare name in the
     local pipe namespace (`\\.\pipe\name`) rather than open an ordinary file of that
     name. Pipes are opened with identification-level impersonation only, so a daemon
     cannot act as the tray (which may run elevated). std has no pipe timeouts, so
     `pipe.rs` uses overlapped I/O: a busy pipe is waited for (`WaitNamedPipeW`) only
     until the connect deadline, and each read or write that outlasts the timeout is
     cancelled (`CancelIoEx`) and collected before it returns `TimedOut`. A closed
     server end reads as the end of the stream.
   - Send `{"type":"hello","clientId":"paseo-tray-<pid>","clientType":"cli",
     "protocolVersion":1,"capabilities":{"explicit_event_subscriptions":true,
     "evolvable_hello_rejection":true},"auth":{"kind":"localCredential","token":…}}`.
     `auth` is only sent on the legacy route: the token is `<home>/local-credential`,
     trimmed, and must be 43 base64url characters (upstream `readLocalCredential`);
     anything else is an error. Without the file `auth` is omitted. It is never logged.
   - A refused hello arrives as `{"type":"hello.rejected","reason":…,"message"?:…}`
     (asked for with `evolvable_hello_rejection`), followed by a close: code 4401 for
     `password_required` and `incorrect_password`, 4003 for `incompatible_protocol`
     (upstream `rejectHello`). The error leads with what to do, so it survives the menu's
     80-character cut, then says which route refused and why: on the legacy route
     `password_required` or `incorrect_password` means the daemon needs a password, so
     *Password required; stop and start the daemon with Paseo 0.22.0+* (`paseo daemon
     restart` keeps the supervisor, which may be the old one). It holds only what the
     daemon said, never the token. Daemons that send no frame still give their close code
     and reason.
   - Wait for `{"type":"session","message":{"type":"status","payload":{"status":"server_info",…}}}`
     and require `payload.features.daemonStatusRpc`.
   - Ask `{"type":"session","message":{"type":"daemon.get_status.request",
     "requestId":…,"includeProviders":false}}` and read `payload.relay.enabled` from the
     `daemon.get_status.response` with that `requestId` (`relay: null` means disabled).
     `includeProviders: false` matters: provider availability costs the daemon hundreds of
     milliseconds. An `rpc_error` with that `requestId` is a failure. Other messages are
     skipped.
   - Each step has the CLI's 1.5 s timeout, connecting included. On Linux a connect to a
     unix socket whose accept queue is full waits for room for as long as the socket's
     send timeout allows, and std sets none, so the tray makes the socket itself (`rustix`)
     with that timeout as its send timeout; other Unix kernels refuse such a connect at
     once.

   The connection stays open between polls while the same lock (same pid, start time,
   address, server id and effective owner endpoint, the worker's record included) is
   live, so a new owner endpoint means a new connection. It never sends application pings,
   so the daemon's 45 s lease on pinging clients does not apply. If a reused connection
   fails, the tray reconnects once; any failure on a fresh connection is final for that
   poll. A restarted worker under the same supervisor may bind the same owner socket path,
   which is exactly this case.
5. **The lock again.** The answer counts only if the lock it was asked through still
   stands, read and resolved as in step 3; otherwise the daemon was replaced mid-poll and
   the status is unavailable until the next poll, which the lock's change triggers
   (upstream `status.ts`, `DAEMON_REPLACED`).

Any failure along the way (CLI missing, unreadable config or lock, unreachable or
incompatible daemon, refused credential) makes the status **unavailable**, with the
reason in the menu. Nothing unrecognised ever reads as "stopped", which would trigger an
auto-start. Mirrors `paseo daemon status --json` (upstream `commands/daemon/status.ts`),
which also takes the lifecycle from the lock and the relay from `daemon.get_status`.

## When status is read

- **On change.** `watch::Watcher` puts one non-recursive watch on the home, which must
  be a directory, through the `notify` crate (inotify on Linux, `ReadDirectoryChangesW`
  on Windows). It asks only for what can change a file: on Linux close-after-write,
  renames and deletions, as the earlier raw inotify mask did (opens and read-only closes
  are left out, or reading the files would wake the check itself); on Windows, which
  reports no closes, creations, modifications, renames and deletions. Events for files
  other than those an observation reads (`home::OBSERVED`: `paseo.pid`, `config.json`,
  `local-credential` and `worker-owner-endpoint.json`; the daemon's log above all) are
  dropped in `notify`'s callback. The first relevant event opens a 5 ms window that folds
  the rest of the burst; then the same files' raw bytes are compared with what was last
  seen, and only a real change wakes the poller. The watcher only compares bytes; what a
  file means is the poll's business (`local-credential`, say, is only read, and
  validated, on the legacy route, but a change to it still wakes a poll). One list drives both the filter and the
  comparison, so they cannot drift apart. The owner socket itself lives outside the home
  and is not watched; the lock and the worker's record name it. This skips the daemon's
  lock heartbeat, which touches `paseo.pid` every 30 s without changing it (upstream
  `startPidLockHeartbeat`).
- **When the home goes.** If the home itself is removed or moved (even if a new
  directory takes its place at once), the watcher reports an error, or it asks for a
  rescan (events were lost, the home's own removal perhaps among them), the watch no
  longer covers the home, or may not. It marks itself retired, wakes the poller once and
  ends, and the poller re-arms it on the home as it now is. inotify reports the home's
  own removal and move; `ReadDirectoryChangesW` reports its removal but not its move, so
  on Windows the home's parent is watched too (non-recursively, keeping only events for
  the home itself). A burst after which the home is no longer a directory counts the
  same.
- **On a timer.** Every `poll_interval_secs`, for what leaves no trace on disk (a daemon
  killed without removing its lock, a relay change applied live). While the home does not
  exist, the timer alone drives polling and the watcher is retried on each tick.
- **After a daemon command** (start, stop, restart, reload) finishes. Read-only actions
  (opening the WebUI, config or log) do not trigger a poll.

## Commands

| Action  | Command |
| ------- | ------- |
| Start   | `paseo daemon start` |
| Stop    | `paseo daemon stop` |
| Restart | `paseo daemon restart` |
| Reload  | `paseo reload` (`--json` after a password change, see below) |
| Pair    | `paseo daemon pair --json` (`--relay` after the user consents) |

## Editing the daemon config

The daemon settings window reads `<home>/config.json` with the same reader as the status
check (`home::ConfigDocument`) when it opens, so it refuses the same files, then runs `paseo daemon config set` (or
`config unset` for an emptied field) for each changed value. The editable fields are one
table, `FIELDS` in `src/daemon_config.rs`: path,
label, kind, default shown while the key is unset, and whether a restart is needed. Defaults
and paths follow <https://paseo.sh/docs/configuration.md>, the `paseo.config.v1` schema and
upstream `config.ts`.

Value handling: each edit carries the exact JSON value paseo is to store
(`daemon_config::Edit`) and passes it as its JSON text, never with `--string`: without that
flag `config set` stores its argument parsed as JSON (upstream CLI
`commands/daemon/config.ts`), so `"6767"` stays a string, and a JSON string starts with `"`,
so one like `-cache` is not taken for an option as its raw text would be. Text and choices
are strings, a choice only one of its options; flags are booleans; the hostnames list is an
array (a lone `true` stays the boolean); counts are numbers. A rollback restores the value it
read the same way. Unset keys show what
the daemon would use, legacy keys included:

- `daemon.relay.enabled`: on, as above (`COMPAT(relayOptInDefault)`).
- `daemon.hostnames`: the legacy `daemon.allowedHosts` if `daemon.hostnames` is unset. paseo
  reads the file that way (`PersistedConfigSchema` folds `allowedHosts` into `hostnames`
  and drops it), so every `config set`, whatever its path, writes the list back as
  `daemon.hostnames`. The tray reads, and rolls back, the same folded view
  (`daemon_config::as_paseo_reads`).
- `daemon.tools.enabled` (Paseo's tools for agents, default on, applied live): off if the
  legacy `daemon.mcp.enabled` or `daemon.mcp.injectIntoAgents` is `false`
  (`COMPAT(legacyToolsConfig)`, until 2027-06-01). Once `daemon.tools.enabled` is set the
  daemon ignores both legacy keys, MCP endpoint included, so the tray offers only the
  modern switch and leaves the legacy keys as they are.

### What a save reports

Each command runs with `--json`. paseo v0.22.0 writes `config.json`, then asks a running
daemon to reload it (upstream CLI `commands/daemon/config.ts`, server
`DaemonConfigStore.reloadPersisted`). The output is validated once
(`daemon_config::SetResult`); anything else is an error, never "saved":

- `{"action":"saved","appliedPaths","restartRequiredPaths","overrideControlledPaths",…}`,
  without `applied`: a running daemon reloaded the whole file. `restartRequiredPaths` lists
  every path that differs from what the daemon started with, not only this edit's, and is
  recomputed on each reload.
- `{"action":"saved","applied":false,…}`, without the three lists: saved only. paseo prints
  this both when no daemon is running and when it cannot reach a running one.
- Anything else, a `null` where a key belongs or a mix of the two shapes included, is
  unrecognised.
- On failure, stderr (stdout before v0.22.0) holds `{"error":{"code","message","details"}}`
  and the exit status is 1; the tray shows message and code, never `details` (a stack
  trace). See `cli::ReportedError` under [Pairing](#pairing).

Over one save's edits (`daemon_config::Saved`), the last one decides whether a running
daemon took everything, since each reload re-reads the whole file; the restart list is the
latest live report's; override-decided paths are collected from every report. The window
then says one of: saved and applied; saved, with a restart needed for the listed paths
(and a button to restart now); saved, but a launch override (`PASEO_*` variable or flag)
decides the listed paths (never "applied" then); or saved but taken by no running daemon.

### Rollback

A save is all or nothing. Because paseo writes before it reloads, a failed edit may
already be on disk: `CONFIG_SAVED_RELOAD_FAILED` exits 1 with the new value saved (an
extra listen address the daemon cannot parse does this). So on failure the tray does not
trust exit statuses; it compares `config.json` with a snapshot taken before the save,
for every path tried, the failed one included (`daemon_config::save`). Snapshot and every
later read are taken as paseo reads the file (legacy `allowedHosts` folded in, as above),
so a legacy host list is restored as `daemon.hostnames` rather than unset.

- Newest first, each path is read afresh right before it is touched. If it holds what this
  save wrote, it is put back through `config set` with the old JSON value (or `config
  unset` if it was absent). If it holds anything else, someone else changed it meanwhile
  and it is left alone. If the file cannot be read, nothing is written blind.
- The file is read back, and only if every path matches the snapshot does the save count
  as rolled back. Each edit goes through paseo's own read-modify-write of one path, so
  other keys are never touched.

This narrows, but cannot close, the window for another process's edit: the CLI has no
compare-and-set, so a change landing between the tray's read and paseo's own write of the
same path can still be overwritten. The read-back then reports the path rather than
claiming success.

Whether the daemon runs with the restored file is tracked apart from the file itself.
Only a restore that comes back with a live reload confirms it (each reload re-reads the
whole file, so the last restore's counts); `applied: false` cannot, since paseo also
prints it for a daemon it could not reach, unless the lock confirms no daemon is running
(`home::stopped`). The outcome (`daemon_config::Rollback`) is shown as: nothing was saved
(the rollback wrote nothing); nothing was saved and `config.json` was put back; or the
paths that could not be put back or checked, in which case the window closes its now stale
form and points at `config.json`. The last two also say when the daemon could not be
confirmed to have reloaded, since it may then run with some new values. `daemon.auth` cannot be edited through `config set`;
that is why the password is written separately (see below).

## Open WebUI

The URL is built in `Daemon::web_ui_url` from the running daemon's `rpc::Endpoint` (the
lock's `listen`, parsed once), and only with the WebUI feature enabled. The menu item is
enabled from the same URL, so a daemon on a socket shows "Open WebUI" disabled.

- A `host:port` address is split at the last `:`; brackets around an IPv6 host are
  removed when parsing and added back when printing.
- Wildcard hosts become the loopback of their family (empty or `0.0.0.0` → `127.0.0.1`,
  `::` → `::1`), since a wildcard address cannot be browsed to.
- A unix socket or named pipe has no URL.
- The scheme is always `http://`.

Known gap: forms such as `[::ffff:0.0.0.0]` are not treated as wildcards.

## Pairing

`paseo daemon pair --json` returns a `url` (an empty one counts as none). With the relay
disabled it exits 1 and writes a flat object to stderr (v0.22.0), after an
`Offline pairing offer. …` line when the daemon is not running:

```json
{"code":"RELAY_DISABLED","message":"Relay pairing is disabled for this daemon.","action":"Run paseo daemon pair --relay --json to enable it explicitly."}
```

Other `--json` failures are written, also to stderr, as the CLI's generic
`{"error":{"code","message","details"?}}`, pretty-printed; older CLIs wrote it to stdout.
`cli::ReportedError` reads either form from either stream, keeping `code` and `message`
(never the `details` stack trace). The tray branches on `code == "RELAY_DISABLED"`, never
on message text; the dialog then asks for consent and re-runs the command with `--relay`,
which enables the relay in the daemon config. The QR code is rendered from `url` by the
tray (the CLI's own `qr` field is terminal art).

## Password

`paseo daemon set-password` needs a TTY (`PASSWORD_TTY_REQUIRED`), and `paseo daemon
config set` refuses to edit `daemon.auth`, so the tray reproduces what it writes:

- bcrypt, cost 12, over the plain password (no pre-hashing), stored at
  `daemon.auth.password` in `<home>/config.json` (read and validated as
  `home::ConfigDocument`, then `ConfigDocument::set_password_hash`).
- All other keys, unknown ones included, and their order, are preserved; legacy keys are
  not migrated (paseo folds them itself when it next rewrites the file). Missing `daemon`
  and `daemon.auth` objects are created. A file the read above rejects is never
  rewritten, so a `daemon` or `daemon.auth` that is there and not an object (`null`, a
  string, an array, …) is never replaced: the save fails and leaves the file byte for
  byte as it was. That includes an existing password that is not a bcrypt hash, which
  paseo would refuse too; fix it in `config.json`. The output is formatted as paseo writes
  it (two-space indent, trailing newline, no byte-order mark). The file is written to a
  temporary file and renamed; new files get mode `0600` on Unix (on Windows they inherit
  the home's access control, which is private to the user under the profile directory).
- A home without `config.json` gets paseo's own new-home config
  (`home::default_config`) plus the password. A file holding only the password would
  leave `daemon.relay.enabled` out, which starts the daemon with the relay on
  (`COMPAT(relayOptInDefault)`); upstream's offline `set-password` path has that flaw. An
  existing file's relay setting, or lack of one, is left alone.
- bcrypt ignores input past 72 bytes, so longer passwords are rejected.

Then the tray runs `paseo reload --json`, unless the lock, read at that moment rather than
when the window opened, confirms that no daemon is running (`home::stopped`; a starting or
unrecognised one is asked too, and a failure offers a restart). Since v0.22.0 the
daemon reloads `daemon.auth.password` live, with no restart (server
`DaemonPasswordStore.reloadFromPersisted`), and the report says what happened
(`password::Outcome`):

- in `appliedPaths`: the daemon requires the new password now;
- in `overrideControlledPaths`: the daemon was launched with `PASEO_PASSWORD`, which
  decides instead (only `paseo daemon run` passes it on; `paseo daemon start`, which the
  tray uses, launches from the persisted config alone);
- otherwise (a daemon before v0.22.0 lists it in `restartRequiredPaths`), or if the reload
  fails: saved, and the window offers a restart.

A stopped daemon uses the password from its next start. The tray's own observation is not
affected: it reaches a v0.22.0 daemon through the owner endpoint, which needs no password.

The scheme mirrors upstream (`packages/cli/src/commands/daemon/set-password.ts` and
`packages/server/src/server/auth.ts` in the Paseo repo). If paseo changes it, update
`password.rs`. The password is never logged.

## Limits

- Paseo has `PASEO_*` environment overrides (for example `PASEO_WEB_UI_ENABLED`) that the
  tray cannot see. They reach only daemons launched with `paseo daemon run`; `paseo daemon
  start`, which the tray uses, drops them (upstream `DAEMON_SETTING_ENV_KEYS`). The WebUI
  display, and the relay display while stopped, reflect the persisted config. While
  running, the relay display is the daemon's own; while the daemon is unavailable it is
  "unknown". A save reports the paths an override decides.
- Observation works on Linux and Windows, over TCP, unix sockets (Unix) and named pipes
  (Windows).
- The tray never sends a password (`PASEO_PASSWORD`). A password-protected daemon is
  observed through its owner endpoint (v0.22.0 and later) or with the local credential
  (earlier versions); without either it shows as unavailable, with the reason.
- The tray must run as the daemon's user: the owner socket is private to it (`0600` in a
  `0700` directory), and the owner pipe admits only that user, Administrators and SYSTEM.
