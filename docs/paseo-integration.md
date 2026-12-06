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
   live if the lock was written during this boot (its `bootId` matches
   `/proc/sys/kernel/random/boot_id`; locks without one are judged by pid alone) and
   `kill(pid, 0)` succeeds or fails with `EPERM`.
   - no live lock: **stopped**
   - live lock, `listen: null`: **starting** (`not_ready` in `paseo daemon status`)
   - live lock with `listen`: **running**, then step 4.
4. **Local RPC** (`rpc::Connection`), only while running, for the live relay state:
   - Connect to the lock's `listen`, parsed once into `rpc::Endpoint`: `ws://<host:port>/ws`
     (wildcard hosts become the loopback of their family: `0.0.0.0` → `127.0.0.1`,
     `::` → `::1`; every address a name resolves to is tried within the timeout), or the
     unix socket for `/path` and `unix:///path`.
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

- **On change.** `watch::Watcher` puts one inotify watch on the home directory
  (`CLOSE_WRITE`, `MOVED_TO`, `MOVED_FROM`, `DELETE`, and the directory's own removal).
  Events for files other than `paseo.pid`, `config.json` and `local-credential` (the
  daemon's log above all) are dropped by name. The first relevant event opens a 5 ms
  window that folds the rest of the burst; then the three files' contents are compared
  with what was last seen, and only a real change wakes the poller. This skips the
  daemon's lock heartbeat, which reopens `paseo.pid` for writing every 30 s without
  changing it (upstream `startPidLockHeartbeat`). Removing or moving the home wakes the
  poller once and ends the watch. The watcher's stop pipe is close-on-exec, so `paseo`
  children cannot inherit it.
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
enabled from the same URL, so a daemon on a unix socket shows "Open WebUI" disabled.

- A `host:port` address is split at the last `:`; brackets around an IPv6 host are
  removed when parsing and added back when printing.
- Wildcard hosts become the loopback of their family (empty or `0.0.0.0` → `127.0.0.1`,
  `::` → `::1`), since a wildcard address cannot be browsed to.
- A unix socket has no URL.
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
  and renamed; new files get mode `0600`.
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
- Observation is Linux-only (inotify, `/proc` boot id), matching the supported platform.
- A daemon that needs a password but has no local credential for the tray shows as
  unavailable; the tray does not send `PASEO_PASSWORD`.
