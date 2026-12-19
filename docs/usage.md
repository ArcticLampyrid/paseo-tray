# Usage

## Tray icon

The Paseo logo on a rounded square. The colour shows the daemon status:

| Icon                    | Meaning                                             |
| ----------------------- | --------------------------------------------------- |
| green square            | daemon running                                      |
| grey outline, grey logo | daemon stopped                                      |
| amber square            | checking, starting, stopping, restarting, reloading |
| red square              | unavailable: the `paseo` CLI is missing, or the daemon's files or local connection could not be read (the menu shows why) |

Only "stopped" differs by shape; the other states are told apart by colour alone.

## Clicking the icon

A left-click does the most useful next thing for the current state (the menu is on
right-click):

| Daemon state                      | Left-click                               |
| --------------------------------- | ---------------------------------------- |
| stopped                           | start the daemon                         |
| running, WebUI enabled            | open the WebUI                           |
| running, WebUI disabled           | nothing                                  |
| unavailable                       | open the tray settings                   |
| busy, or before the first check   | nothing                                  |

## Menu

- **Status**: the daemon state, with a coloured dot (🟢 running, ⚪ stopped, 🟡 busy,
  🔴 unavailable).
- **Address / Relay** (marked ✎): the address the daemon is bound to (the configured one,
  marked "(configured)", while stopped) and whether the relay is enabled ("unknown" while
  the daemon is unavailable). Clicking either opens the daemon settings.
- **Start / Stop daemon**, **Restart daemon**, **Reload config**: restart and reload are
  available only while the daemon is running. While one of these commands runs, and until
  the daemon has been checked again after it, the status shows the transition (for example
  "restarting…") and the controls are disabled. Only one daemon command or save runs at a
  time: while one does, the others (including Save in the password, pairing and daemon
  settings windows) are disabled.
- **Open WebUI**: available when the WebUI is enabled in the daemon config. When it is
  not, the item is shown greyed out as "Open WebUI (disabled)", with an **Enable WebUI…**
  item below it that opens the daemon settings with the WebUI box already ticked.
- **Pair a device…**: a window with the pairing QR code and link. If the relay is off, it
  asks before enabling it, because that changes the daemon config.
- **Set password…**: a window with new and confirm fields. The password is saved to the
  daemon config and a running daemon reloads it at once, without a restart (Paseo
  0.22.0+). The window says if the daemon's `PASEO_PASSWORD` overrides it, and offers a
  restart only when the daemon could not take it live. Setting a password on a new home
  does not turn the relay on.
- **Configuration**:
  - *Tray settings…*: see [configuration.md](configuration.md).
  - *Daemon settings…*: bind address, relay, WebUI and more (see below).
  - *View daemon log*.
- **Quit**: stops the daemon first if the "stop daemon when the tray quits" setting is on,
  and lets a launch-at-login change still in progress (and any saved after it) finish;
  daemon commands are ignored meanwhile. A command or save already running finishes first,
  and the daemon is checked again before the tray decides whether to stop it. The stop is
  tried once: if it fails, the tray quits anyway. On Unix, SIGINT and SIGTERM do the same. On
  Windows, logging off, restarting and shutting down do the same: Windows waits (showing
  "Stopping the Paseo daemon…") while the daemon stops, for up to 20 seconds (the tray's
  own limit; Windows may end hidden apps sooner, especially on shutdown), and lets you
  end the session anyway. Ending the tray's process from Task Manager leaves the daemon
  running.

The most recent command failure appears as an `Error:` line at the top of the menu.

## Daemon settings

A window for the daemon's own configuration, with the groups listed on the left:

- **Network**: bind address (use `0.0.0.0:<port>` to accept other machines), relay, WebUI,
  extra accepted hostnames.
- **Agents**: Paseo's tools for agents (`daemon.tools.enabled`, on by default; it replaces
  the older MCP switches), archiving after merge, the worktrees folder.
- **Logging**: console and file log levels, how many log files are kept.

Settings marked ↻ only take effect after a daemon restart. Emptying a text field removes the
key, so the daemon's default applies again. **Open config.json** edits the file directly for
anything not listed here.

Saving applies what a running daemon can take immediately (the relay, the tools) and tells
you which changes need a restart, with a button to restart now, and which ones a launch
override (`PASEO_*` variable) decides instead. If the daemon is stopped, the changes take
effect when it next starts.

A save is all or nothing. If one change fails, the ones already saved, and the failed one
if paseo wrote it before failing, are put back, and the window says so only once
`config.json` has been read back and matches. If something could not be put back, the
window names the settings to check in `config.json`, and it says when the daemon could not
be confirmed to have reloaded the restored file. A setting someone else changed meanwhile
is left as they set it. Saving goes through the `paseo` CLI one setting at a time, so it
cannot be made strictly atomic against another program editing the same setting at the
same moment; the read-back catches that case instead of hiding it.

The relay box is ticked for a config that does not mention the relay: Paseo still starts
such a daemon with the relay on (until 2027-01-31). New homes created by Paseo, or by the
tray's password window, have it off.
