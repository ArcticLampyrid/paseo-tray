# Configuration

Use **Configuration → Settings…** in the tray menu. Changes apply as soon as they are
saved to `config.toml`, without restarting the tray. If they cannot be (the daemon home
cannot be resolved, or the file cannot be written), nothing changes and the Settings window
stays open and says why. Changing the CLI path or daemon home switches to another daemon:
its windows (password, pairing, daemon settings) close. That save is refused while a
daemon command or save is running or the tray is quitting: nothing is saved, and the
Settings window says why. Changing only the poll interval or the other options keeps
watching the same daemon.

Settings are stored in `~/.config/paseo-tray/config.toml` on Linux and
`%APPDATA%\paseo-tray\config.toml` on Windows (the platform's config directory
elsewhere). You can edit the file by hand, but it is only read when the
tray starts. Every key is optional; a missing file means the defaults below. If the file
cannot be read or is invalid (bad TOML, a wrong type, an interval out of range), the tray
starts with the defaults but with `auto_start_daemon` and `auto_stop_daemon` off, so it
neither starts nor stops a daemon on settings you did not choose, and shows the error in
its menu until the Settings window saves over the broken file. A symlink to a file that is
gone counts as broken, not missing.

```toml
cli_path = "/usr/local/bin/paseo"   # omit to search PATH
home = "/home/me/.paseo"            # daemon home; omit for $PASEO_HOME, else ~/.paseo
auto_start_daemon  = true           # start the daemon when the tray launches
auto_stop_daemon   = true           # stop the daemon when the tray quits
poll_interval_secs = 5              # safety-net re-check interval, 1 to 3600
```

`cli_path` and `PATH` are searched as a shell would, so on Windows the `paseo.cmd` that
npm installs is found as `paseo`.

On Windows, write paths as TOML literal strings (single quotes), in which backslashes are
not escapes:

```toml
cli_path = 'C:\Users\you\AppData\Roaming\npm\paseo.cmd'
home = 'C:\Users\you\.paseo'
```

The tray notices changes to the daemon's lock and config files immediately, so
`poll_interval_secs` only bounds how late it can be about things that leave no trace on
disk (a daemon that crashes, or relay changes applied live). A check takes well under a
millisecond and starts no processes.

## Daemon lifecycle

- `auto_start_daemon` starts the daemon after the first status check, only if it is
  stopped. A daemon that is already running is left alone.
- `auto_stop_daemon` stops the daemon on quit even if it was already running before the
  tray started.

## Launch at login

A checkbox in the Settings window. It registers the tray's current executable with the OS
(an XDG autostart entry on Linux, a LaunchAgent on macOS, a `paseo-tray` value under
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` on Windows, never the machine-wide
key), so install the binary somewhere stable first. On Windows a value disabled in Task
Manager's Startup apps counts as off, and turning the setting on enables it again; any
other mode removes the value, disabled or not, so that enabling it there later cannot
start a second tray.

On Windows a second checkbox, **Launch as administrator**, starts the tray (and so the
daemon it starts) elevated. The `Run` key cannot do that, so this mode is a Task Scheduler
task named `paseo-tray-<your SID>` instead (so each user of a shared machine has their
own): started at your logon, in your session, with the highest rights you have, on battery
too, with no time limit and at normal priority. Creating it needs administrator rights, so
saving shows a UAC prompt unless the tray is already elevated; declining it keeps the
previous mode. Turning it off deletes the task, which usually needs no prompt; where
Windows refuses the delete, a UAC prompt follows. Only one of the two registrations exists
at a time: a change that fails part-way is undone, putting back a `Run` value turned off
in Task Manager as it was, and if undoing fails too, the error says so. Saves made while a change is still waiting (on a prompt, say) are applied in
turn once it finishes, and the Settings window shows the latest one saved; quitting
waits for them. The OS registration is the only record of this setting; it is not stored
in `config.toml`. If it cannot be read, the tray takes it as unknown rather than off, so
the next save is registered whatever it is.

Security: in this mode the tray runs as administrator at every logon, and so does every
`paseo` command it runs, which is the CLI configured in these settings (or the one found on
`PATH`). Anyone who can replace that program, or the tray's executable, gets
administrator rights at your next logon, so keep both where only administrators can
write, such as under `Program Files`.
