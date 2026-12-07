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
2. **`<home>/config.json`** (`home::Config`): a missing file means paseo's defaults; a
   leading byte-order mark is ignored. Read: `daemon.listen` (default `127.0.0.1:6767`;
   the first entry of a comma-separated TCP list), `daemon.relay.enabled` (default
   `false`), `features.webUi.enabled` (default `false`) and `log.file.path` (default
   `daemon.log`, relative to the home). Unparseable JSON, a `version` other than 1, or a
   wrong type at one of these keys is an error. Unlike paseo the tray does not reject unknown keys; the daemon itself
   reports those when it starts.
3. **`<home>/paseo.pid`** (`home::Lock`, upstream `pid-lock.ts`): JSON
   `{ pid, startedAt, listen, bootId?, … }`; `listen` must be present (`null` or an
   address). Missing means no daemon. The supervisor writes the file in place, so an empty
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
4. **Local RPC** (`rpc::Connection`), only while running, for the live relay state:
   - Connect to the lock's `listen`, parsed once into `rpc::Endpoint`: `ws://<host:port>/ws`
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
     "protocolVersion":1,"capabilities":{"explicit_event_subscriptions":true},
     "auth":{"kind":"localCredential","token":…}}`. The token is `<home>/local-credential`,
     trimmed, and must be 43 base64url characters (upstream `readLocalCredential`);
     anything else is an error. Without the file `auth` is omitted. It is never logged.
   - Wait for `{"type":"session","message":{"type":"status","payload":{"status":"server_info",…}}}`
     and require `payload.features.daemonStatusRpc`.
   - Ask `{"type":"session","message":{"type":"daemon.get_status.request",
     "requestId":…,"includeProviders":false}}` and read `payload.relay.enabled` from the
     `daemon.get_status.response` with that `requestId` (`relay: null` means disabled).
     `includeProviders: false` matters: provider availability costs the daemon hundreds of
     milliseconds. An `rpc_error` with that `requestId` is a failure. Other messages are
     skipped.
   - Each step has the CLI's 1.5 s timeout.

   The connection stays open between polls while the same lock (same pid, start time and
   address) is live. It never sends application pings, so the daemon's 45 s lease on
   pinging clients does not apply. If a reused connection fails, the tray reconnects
   once; any failure on a fresh connection is final for that poll.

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
  other than `paseo.pid`, `config.json` and `local-credential` (the daemon's log above
  all) are dropped in `notify`'s callback. The first relevant event opens a 5 ms window
  that folds the rest of the burst; then the three files' contents are compared with
  what was last seen, and only a real change wakes the poller. This skips the daemon's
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
| Reload  | `paseo reload` |
| Pair    | `paseo daemon pair --json` (`--relay` after the user consents) |

## Editing the daemon config

The daemon settings window reads `<home>/config.json` with the same reader as the status
check (`home::read_config`) when it opens, then runs `paseo daemon config set` (or
`config unset` for an emptied field) for each changed value. The editable fields are one
table, `FIELDS` in `src/daemon_config.rs`: path,
label, kind, default shown while the key is unset, and whether a restart is needed. Defaults
and paths follow <https://paseo.sh/docs/configuration.md> and the `paseo.config.v1` schema.

Value handling: text is passed with `--string` (otherwise a value like `6767` is parsed as a
number); flags as `true`/`false`; the hostnames list as a JSON array (a lone `true` stays the
boolean); counts as numbers. When `daemon.hostnames` is unset the form shows the legacy
`daemon.allowedHosts`, as the daemon falls back to it; saving writes `daemon.hostnames`.

Run with `--json`, the command saves the value, and a running daemon reloads it. The result
lists `appliedPaths` and `restartRequiredPaths`; the window offers a restart only for the
latter (the daemon decides; for example the bind address and the WebUI need one, the relay does not). `daemon.auth`
cannot be edited this way; that is why the password is written separately (see below).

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

`paseo daemon pair --json` returns a `url`. With the relay disabled it fails with
`RELAY_DISABLED`; the dialog then asks for consent and re-runs the command with `--relay`,
which enables the relay in the daemon config. The QR code is rendered from `url` by the
tray (the CLI's own `qr` field is terminal art).

## Password

`paseo daemon set-password` needs a TTY, so the tray reproduces what it does:

- bcrypt, cost 12, over the plain password (no pre-hashing), stored at
  `daemon.auth.password` in `<home>/config.json` (read with `home::read_config`).
- All other keys, and their order, are preserved. The file is written to a temporary file
  and renamed; new files get mode `0600` on Unix (on Windows they inherit the home's
  access control, which is private to the user under the profile directory).
- bcrypt ignores input past 72 bytes, so longer passwords are rejected.
- The daemon must be restarted to use the new password.

The scheme mirrors upstream (`packages/cli/src/commands/daemon/set-password.ts` and
`packages/server/src/server/auth.ts` in the Paseo repo). If paseo changes it, update
`password.rs`. `paseo daemon config set` refuses to edit `daemon.auth`, which is why this
is not done through the CLI. The password is never logged.

## Limits

- Paseo has `PASEO_*` environment overrides (for example `PASEO_WEB_UI_ENABLED`) that the
  tray cannot see, so the WebUI display, and the relay display while stopped, reflect the
  persisted config. While running, the relay display is the daemon's own.
- Observation works on Linux and Windows, over TCP, unix sockets (Unix) and named pipes
  (Windows).
- A daemon that needs a password but has no local credential for the tray shows as
  unavailable; the tray does not send `PASEO_PASSWORD`.
