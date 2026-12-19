//! The daemon settings the tray can edit: one table (`FIELDS`) drives the dialog's `Form`,
//! the reading of `config.json` values and the `paseo daemon config` edits that save them.
//! Paths, defaults and restart needs follow https://paseo.sh/docs/configuration.md and
//! the `paseo.config.v1` schema.

use crate::{cli::Cli, home};
use anyhow::Context;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Network,
    Agents,
    Logging,
}

impl Group {
    pub const ALL: [Group; 3] = [Group::Network, Group::Agents, Group::Logging];

    pub fn title(self) -> &'static str {
        match self {
            Group::Network => "Network",
            Group::Agents => "Agents",
            Group::Logging => "Logging",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Free text; empty means "unset".
    Text,
    /// Checkbox; shows `default` while the key is unset.
    Flag { default: bool },
    /// One of `options`; shows `options[default]` while the key is unset.
    Choice {
        options: &'static [&'static str],
        default: usize,
    },
    /// Comma-separated strings stored as an array (a lone `true` stays the boolean).
    List,
    /// Positive whole number; empty means "unset".
    Count,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    pub group: Group,
    pub path: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    pub kind: Kind,
    /// Takes effect only after a daemon restart.
    pub restart: bool,
}

const LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error", "fatal"];

const fn field(
    group: Group,
    path: &'static str,
    label: &'static str,
    hint: &'static str,
    kind: Kind,
    restart: bool,
) -> Field {
    Field {
        group,
        path,
        label,
        hint,
        kind,
        restart,
    }
}

static FIELDS: [Field; 10] = [
    field(
        Group::Network,
        "daemon.listen",
        "Bind address",
        "host:port. Use 0.0.0.0:<port> to accept other machines.",
        Kind::Text,
        true,
    ),
    // COMPAT(relayOptInDefault): an omitted flag means on (see the constant).
    field(
        Group::Network,
        "daemon.relay.enabled",
        "Relay",
        "Reach this daemon through the Paseo relay.",
        Kind::Flag {
            default: home::RELAY_ENABLED_IF_OMITTED,
        },
        false,
    ),
    field(
        Group::Network,
        "features.webUi.enabled",
        "WebUI",
        "Serve the bundled web UI from the daemon.",
        Kind::Flag {
            default: home::WEB_UI_ENABLED_IF_OMITTED,
        },
        true,
    ),
    field(
        Group::Network,
        "daemon.hostnames",
        "Extra hostnames",
        "Comma-separated names the daemon accepts, or true for any.",
        Kind::List,
        false,
    ),
    // Supersedes `daemon.mcp.enabled`/`injectIntoAgents`: once set, paseo ignores both.
    field(
        Group::Agents,
        "daemon.tools.enabled",
        "Paseo tools for agents",
        "Give agents Paseo's tools (other agents, schedules, browser, …).",
        Kind::Flag { default: true },
        false,
    ),
    field(
        Group::Agents,
        "daemon.autoArchiveAfterMerge",
        "Archive after merge",
        "Archive an agent's worktree once its branch is merged.",
        Kind::Flag { default: false },
        false,
    ),
    field(
        Group::Agents,
        "worktrees.root",
        "Worktrees folder",
        "Empty = <home>/worktrees. Existing worktrees stay where they are.",
        Kind::Text,
        true,
    ),
    field(
        Group::Logging,
        "log.console.level",
        "Console level",
        "",
        Kind::Choice {
            options: LEVELS,
            default: 2,
        },
        true,
    ),
    field(
        Group::Logging,
        "log.file.level",
        "File level",
        "",
        Kind::Choice {
            options: LEVELS,
            default: 0,
        },
        true,
    ),
    field(
        Group::Logging,
        "log.file.rotate.maxFiles",
        "Log files kept",
        "Empty = 2 (the active file plus one rotated).",
        Kind::Count,
        true,
    ),
];

/// What the dialog edits for one field: a checkbox's state, or the text of any other kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValue {
    Text(String),
    Flag(bool),
}

/// One field with the value the dialog shows for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub field: &'static Field,
    pub value: FieldValue,
}

/// Every field, in `FIELDS` order; a field is addressed by its index. Each value matches its
/// field's kind: `Flag` for a flag, `Text` otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form(Vec<Entry>);

impl Form {
    /// Replaces the value of field `index`.
    ///
    /// Panics if `index` is out of range or `value` does not match the field's kind: either
    /// is a wiring bug in the caller.
    pub fn set(&mut self, index: usize, value: FieldValue) {
        let entry = &mut self.0[index];
        assert_eq!(
            matches!(value, FieldValue::Flag(_)),
            matches!(entry.field.kind, Kind::Flag { .. }),
            "{}: value of the wrong kind",
            entry.field.path
        );
        entry.value = value;
    }

    /// The form with the flag at `path` switched on (used by "Enable WebUI…").
    pub fn with_flag_on(mut self, path: &str) -> Form {
        if let Some(i) = self.0.iter().position(|e| e.field.path == path) {
            self.set(i, FieldValue::Flag(true));
        }
        self
    }

    /// The fields of each group in `Group::ALL` order, with their indices.
    pub fn groups(&self) -> impl Iterator<Item = (Group, impl Iterator<Item = (usize, &Entry)>)> {
        Group::ALL.into_iter().map(move |group| {
            let entries = self.0.iter().enumerate();
            (group, entries.filter(move |(_, e)| e.field.group == group))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// `value` exactly as paseo should store it.
    Set {
        path: &'static str,
        value: Value,
    },
    Unset {
        path: &'static str,
    },
}

impl Edit {
    /// `paseo` arguments. `config set` stores its argument parsed as JSON, so the value goes
    /// as JSON text whatever its type. Not `--string` with the raw text: a string starting
    /// with `-` would be taken for an option, while a JSON string starts with `"`.
    pub fn args(&self) -> Vec<String> {
        let (command, path, value) = match self {
            Edit::Set { path, value } => ("set", path, Some(value.to_string())),
            Edit::Unset { path } => ("unset", path, None),
        };
        ["daemon", "config", command, path]
            .map(String::from)
            .into_iter()
            .chain(value)
            .collect()
    }

    pub fn path(&self) -> &'static str {
        match self {
            Edit::Set { path, .. } | Edit::Unset { path } => path,
        }
    }

    /// The value paseo stores for this edit; `None` for an unset.
    fn stored(&self) -> Option<&Value> {
        match self {
            Edit::Set { value, .. } => Some(value),
            Edit::Unset { .. } => None,
        }
    }

    /// The edit that puts `path` back to `value` exactly (`None`: absent).
    fn restoring(path: &'static str, value: Option<&Value>) -> Edit {
        match value {
            Some(value) => Edit::Set {
                path,
                value: value.clone(),
            },
            None => Edit::Unset { path },
        }
    }
}

fn lookup<'a>(config: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(config, |v, key| v.get(key))
}

fn value_of(kind: Kind, value: Option<&Value>) -> FieldValue {
    let text = match (kind, value) {
        (Kind::Flag { .. }, Some(Value::Bool(b))) => return FieldValue::Flag(*b),
        (Kind::Flag { default }, _) => return FieldValue::Flag(default),
        (Kind::Choice { options, .. }, Some(Value::String(s))) if options.contains(&s.as_str()) => {
            s.clone()
        }
        (Kind::Choice { options, default }, _) => options[default].to_string(),
        (Kind::Text, Some(Value::String(s))) => s.clone(),
        (Kind::List, Some(Value::Bool(true))) => "true".into(),
        (Kind::List, Some(Value::Array(items))) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        (Kind::Count, Some(Value::Number(n))) => n.to_string(),
        _ => String::new(),
    };
    FieldValue::Text(text)
}

/// The form for a `config.json` value (as read by `home::ConfigDocument`).
pub fn read(config: &Value) -> Form {
    let config = as_paseo_reads(config.clone());
    Form(
        FIELDS
            .iter()
            .map(|field| {
                let value = lookup(&config, field.path)
                    .cloned()
                    .or_else(|| legacy(&config, field.path));
                Entry {
                    field,
                    value: value_of(field.kind, value.as_ref()),
                }
            })
            .collect(),
    )
}

/// `config.json` as paseo reads it (`PersistedConfigSchema`): the legacy `daemon.allowedHosts`
/// becomes `daemon.hostnames` unless that is set, and is dropped. Every `config set` writes
/// the file back in this form, so a save and its rollback compare and restore this view:
/// otherwise a legacy list would read as "no hostnames" and be unset by a rollback.
fn as_paseo_reads(mut config: Value) -> Value {
    if let Some(daemon) = config.get_mut("daemon").and_then(Value::as_object_mut) {
        if let Some(legacy) = daemon.remove("allowedHosts") {
            daemon.entry("hostnames").or_insert(legacy);
        }
    }
    config
}

/// What paseo makes of the legacy keys it still honours while `path` is unset.
fn legacy(config: &Value, path: &str) -> Option<Value> {
    match path {
        // COMPAT(legacyToolsConfig), upstream `config.ts` until 2027-06-01: either legacy
        // MCP switch turned off turns the tools off.
        "daemon.tools.enabled" => ["daemon.mcp.enabled", "daemon.mcp.injectIntoAgents"]
            .iter()
            .any(|p| lookup(config, p) == Some(&Value::Bool(false)))
            .then_some(Value::Bool(false)),
        _ => None,
    }
}

fn edit_for(field: &Field, value: &FieldValue) -> Result<Edit, String> {
    let set = |value| {
        Ok(Edit::Set {
            path: field.path,
            value,
        })
    };
    let unset = Ok(Edit::Unset { path: field.path });
    let text = match value {
        FieldValue::Flag(on) => return set(Value::Bool(*on)),
        FieldValue::Text(text) => text.trim(),
    };
    match field.kind {
        Kind::Text if text.is_empty() => unset,
        Kind::Text => set(text.into()),
        Kind::Choice { options, .. } if options.contains(&text) => set(text.into()),
        Kind::Choice { options, .. } => Err(format!(
            "{} must be one of {}",
            field.label,
            options.join(", ")
        )),
        Kind::List => {
            let items: Vec<&str> = text
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            match items.as_slice() {
                [] => unset,
                ["true"] => set(Value::Bool(true)),
                _ => set(items.into()),
            }
        }
        Kind::Count if text.is_empty() => unset,
        Kind::Count => match text.parse::<u32>() {
            Ok(n) if n > 0 => set(n.into()),
            _ => Err(format!("{} must be a positive whole number", field.label)),
        },
        Kind::Flag { .. } => unreachable!("{}: a flag's value is a `FieldValue::Flag`", field.path),
    }
}

/// The values read the same in the dialog: text equal once trimmed, or the same flag. Not
/// whether they would be stored alike (`a, b` and `a,b` differ here, as do `3` and `03`).
fn same(a: &FieldValue, b: &FieldValue) -> bool {
    match (a, b) {
        (FieldValue::Text(a), FieldValue::Text(b)) => a.trim() == b.trim(),
        _ => a == b,
    }
}

/// The edits that turn `from` into `to`; an error names the first invalid field.
pub fn edits(from: &Form, to: &Form) -> Result<Vec<Edit>, String> {
    from.0
        .iter()
        .zip(&to.0)
        .filter(|(a, b)| !same(&a.value, &b.value))
        .map(|(_, wanted)| edit_for(wanted.field, &wanted.value))
        .collect()
}

/// What a running daemon reported after reloading `config.json` (`paseo reload --json`, and
/// `paseo daemon config set/unset --json` when a daemon took the edit). Upstream
/// `DaemonConfigStore.reloadPersisted`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reloaded {
    /// Changed and now in effect.
    pub applied_paths: Vec<String>,
    /// Every path that differs from what the daemon started with and needs a restart, not
    /// only those of this edit; recomputed in full on each reload.
    pub restart_required_paths: Vec<String>,
    /// Changed, but a launch override (`PASEO_*` variable or flag) decides the value.
    pub override_controlled_paths: Vec<String>,
}

/// `paseo reload --json`: makes the running daemon re-read `config.json`.
pub fn reload(cli: &Cli) -> anyhow::Result<Reloaded> {
    cli.json(&["reload", "--json"])
}

/// One saved edit, as `paseo daemon config set/unset --json` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SetResult {
    /// A running daemon reloaded the file, this edit included.
    Live(Reloaded),
    /// Saved only: no daemon is running, or none could be reached (paseo cannot tell).
    Stored,
}

impl SetResult {
    /// Validated once: anything but the two shapes paseo prints is an error, never "saved".
    /// `null` is never taken for a missing key, nor a mix of the two shapes for either.
    fn parse(text: &str) -> anyhow::Result<SetResult> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            action: String,
            #[serde(default, deserialize_with = "home::present")]
            applied: Option<bool>,
            #[serde(default, deserialize_with = "home::present")]
            applied_paths: Option<Vec<String>>,
            #[serde(default, deserialize_with = "home::present")]
            restart_required_paths: Option<Vec<String>>,
            #[serde(default, deserialize_with = "home::present")]
            override_controlled_paths: Option<Vec<String>>,
        }
        let unrecognised = "unrecognised `config set` output";
        let raw: Raw = serde_json::from_str(text).context(unrecognised)?;
        anyhow::ensure!(raw.action == "saved", unrecognised);
        match raw {
            Raw {
                applied: Some(false),
                applied_paths: None,
                restart_required_paths: None,
                override_controlled_paths: None,
                ..
            } => Ok(SetResult::Stored),
            Raw {
                applied: None,
                applied_paths: Some(applied_paths),
                restart_required_paths: Some(restart_required_paths),
                override_controlled_paths: Some(override_controlled_paths),
                ..
            } => Ok(SetResult::Live(Reloaded {
                applied_paths,
                restart_required_paths,
                override_controlled_paths,
            })),
            _ => anyhow::bail!(unrecognised),
        }
    }
}

/// A save that went through.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Saved {
    /// A running daemon reloaded the file after the last edit, so after all of them.
    /// Otherwise none took the last one: it was stopped, or could not be reached.
    pub live: bool,
    /// From the latest live reload, which recomputes the full set.
    pub restart_required: Vec<String>,
    /// Every path a launch override decided, over all the reloads.
    pub override_controlled: Vec<String>,
}

impl Saved {
    fn add(&mut self, result: SetResult) {
        let SetResult::Live(reloaded) = result else {
            self.live = false;
            return;
        };
        self.live = true;
        self.restart_required = reloaded.restart_required_paths;
        for path in reloaded.override_controlled_paths {
            if !self.override_controlled.contains(&path) {
                self.override_controlled.push(path);
            }
        }
    }

    /// The running daemon should be restarted for everything saved to take effect.
    pub fn restart_needed(&self) -> bool {
        self.live && !self.restart_required.is_empty()
    }

    pub fn message(&self) -> String {
        let mut lines = vec![if !self.live {
            "Saved. No running daemon took it (none is running, or it could not be reached); \
             the daemon uses the new settings when it starts or reloads."
                .to_string()
        } else if !self.restart_required.is_empty() {
            format!(
                "Saved. A daemon restart is needed for: {}.",
                self.restart_required.join(", ")
            )
        } else if !self.override_controlled.is_empty() {
            "Saved.".to_string()
        } else {
            "Saved and applied.".to_string()
        }];
        if !self.override_controlled.is_empty() {
            lines.push(format!(
                "The daemon's launch overrides (PASEO_* variables or flags) decide {}, so the \
                 saved value is not in effect.",
                self.override_controlled.join(", ")
            ));
        }
        lines.join("\n")
    }
}

/// A save that failed, and what became of the edits made before it failed.
#[derive(Debug)]
pub struct Failed {
    pub cause: anyhow::Error,
    pub rollback: Rollback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rollback {
    /// `config.json` holds what it held before; the rollback wrote nothing.
    Untouched,
    /// What this save wrote was undone, as `config.json` read back confirms.
    Restored { daemon_in_sync: bool },
    /// These paths may still differ from before the save: undoing failed, someone else
    /// changed them meanwhile, or `config.json` could not be read.
    Incomplete {
        paths: Vec<&'static str>,
        daemon_in_sync: bool,
    },
}
// `daemon_in_sync`: a running daemon confirmed reloading the file after the rollback's last
// write, or the lock confirms none is running. Otherwise it may still use new values.

impl Failed {
    /// The form no longer matches `config.json`, so it must not be saved again as is.
    pub fn form_is_stale(&self) -> bool {
        matches!(self.rollback, Rollback::Incomplete { .. })
    }

    pub fn message(&self) -> String {
        const UNSYNCED: &str = "The daemon could not be confirmed to have reloaded it and may \
                                still use some of the new values; reload or restart it.";
        let cause = format!("{:#}", self.cause);
        match &self.rollback {
            Rollback::Untouched => format!("Nothing was saved: {cause}"),
            Rollback::Restored {
                daemon_in_sync: true,
            } => format!("Nothing was saved: {cause}\nconfig.json was put back as it was."),
            Rollback::Restored {
                daemon_in_sync: false,
            } => format!(
                "Nothing was saved: {cause}\nconfig.json was put back as it was. {UNSYNCED}"
            ),
            Rollback::Incomplete {
                paths,
                daemon_in_sync,
            } => {
                let mut message = format!(
                    "Saving failed: {cause}\nThese settings could not be put back and may have \
                     changed: {}. Check config.json.",
                    paths.join(", ")
                );
                if !daemon_in_sync {
                    message = format!("{message} {UNSYNCED}");
                }
                message
            }
        }
    }
}

/// What saving needs from outside: `config.json`, `paseo daemon config` and the lock.
trait Paseo {
    fn read(&mut self) -> anyhow::Result<Value>;
    fn run(&mut self, edit: &Edit) -> anyhow::Result<SetResult>;
    /// The lock confirms that no daemon is running.
    fn stopped(&mut self) -> bool;
}

impl Paseo for &Cli {
    fn read(&mut self) -> anyhow::Result<Value> {
        home::ConfigDocument::read(self.home()).map(home::ConfigDocument::into_value)
    }

    fn run(&mut self, edit: &Edit) -> anyhow::Result<SetResult> {
        let mut args = edit.args();
        args.push("--json".into());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        SetResult::parse(&self.output(&args)?)
    }

    fn stopped(&mut self) -> bool {
        home::stopped(self.home())
    }
}

/// Saves the edits through paseo, one `config set/unset` each; a running daemon reloads
/// after each. A save is all or nothing: see `save`.
pub fn apply(cli: &Cli, edits: &[Edit]) -> Result<Saved, Failed> {
    save(&mut { cli }, edits)
}

fn read_as_paseo(paseo: &mut impl Paseo) -> anyhow::Result<Value> {
    paseo.read().map(as_paseo_reads)
}

/// paseo writes `config.json` before it asks the daemon to reload, so a failed edit may
/// already be on disk (`CONFIG_SAVED_RELOAD_FAILED`). On failure, then, every path tried so
/// far, the failed one included, is put back newest first if it holds what this save wrote;
/// one holding anything else is someone else's and left alone. Ownership is checked on a
/// fresh read right before each restore, which narrows but cannot close the window for
/// another process's edit (the CLI offers no compare-and-set). Only a read-back that matches
/// the snapshot counts as rolled back. Each edit touches one path through paseo's own
/// read-modify-write, so other keys are kept.
fn save(paseo: &mut impl Paseo, edits: &[Edit]) -> Result<Saved, Failed> {
    let before = read_as_paseo(paseo).map_err(|cause| Failed {
        cause,
        rollback: Rollback::Untouched,
    })?;
    let mut saved = Saved::default();
    for (i, edit) in edits.iter().enumerate() {
        match paseo.run(edit) {
            Ok(result) => saved.add(result),
            Err(cause) => {
                let rollback = roll_back(paseo, &before, &edits[..=i]);
                return Err(Failed { cause, rollback });
            }
        }
    }
    Ok(saved)
}

fn roll_back(paseo: &mut impl Paseo, before: &Value, tried: &[Edit]) -> Rollback {
    // Whether a running daemon reloaded after the rollback's latest write; each reload
    // re-reads the whole file. `None` until the rollback writes.
    let mut reloaded = None;
    for edit in tried.iter().rev() {
        // Unreadable: whose the value is cannot be told, so it is not written blind; the
        // read-back below reports it.
        let Ok(now) = read_as_paseo(paseo) else {
            continue;
        };
        let (was, is) = (lookup(before, edit.path()), lookup(&now, edit.path()));
        if is != was && is == edit.stored() {
            // Only a live reload confirms the daemon took it: `Stored` is also what paseo
            // reports when it cannot reach a running daemon. A failed restore may still have
            // been written (its own reload failing); the read-back decides that.
            reloaded = Some(matches!(
                paseo.run(&Edit::restoring(edit.path(), was)),
                Ok(SetResult::Live(_))
            ));
        }
    }
    let left: Vec<_> = match read_as_paseo(paseo) {
        Ok(after) => tried
            .iter()
            .map(Edit::path)
            .filter(|path| lookup(&after, path) != lookup(before, path))
            .collect(),
        Err(_) => tried.iter().map(Edit::path).collect(),
    };
    let mut daemon_in_sync = || reloaded == Some(true) || paseo.stopped();
    match (left.is_empty(), reloaded.is_some()) {
        (false, _) => Rollback::Incomplete {
            paths: left,
            daemon_in_sync: daemon_in_sync(),
        },
        (true, true) => Rollback::Restored {
            daemon_in_sync: daemon_in_sync(),
        },
        (true, false) => Rollback::Untouched,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn index(path: &str) -> usize {
        FIELDS.iter().position(|f| f.path == path).unwrap()
    }

    fn at<'a>(form: &'a Form, path: &str) -> &'a FieldValue {
        &form.0[index(path)].value
    }

    fn text(text: &str) -> FieldValue {
        FieldValue::Text(text.into())
    }

    fn set_to(path: &'static str, value: Value) -> Edit {
        Edit::Set { path, value }
    }

    #[test]
    fn paths_are_unique() {
        for (i, f) in FIELDS.iter().enumerate() {
            assert!(
                FIELDS[i + 1..].iter().all(|g| g.path != f.path),
                "{}",
                f.path
            );
        }
    }

    #[test]
    fn unset_keys_show_their_defaults() {
        let form = read(&json!({}));
        assert_eq!(at(&form, "daemon.tools.enabled"), &FieldValue::Flag(true));
        assert_eq!(
            at(&form, "features.webUi.enabled"),
            &FieldValue::Flag(false)
        );
        assert_eq!(at(&form, "log.console.level"), &text("info"));
        assert_eq!(at(&form, "log.file.level"), &text("trace"));
        assert_eq!(at(&form, "daemon.listen"), &text(""));
    }

    #[test]
    fn reads_configured_values() {
        let form = read(&json!({
            "daemon": { "listen": "0.0.0.0:80", "hostnames": ["a", "b"], "relay": { "enabled": true } },
            "log": { "file": { "rotate": { "maxFiles": 5 } } }
        }));
        assert_eq!(at(&form, "daemon.listen"), &text("0.0.0.0:80"));
        assert_eq!(at(&form, "daemon.hostnames"), &text("a, b"));
        let legacy = read(&json!({ "daemon": { "allowedHosts": ["old"] } }));
        assert_eq!(at(&legacy, "daemon.hostnames"), &text("old"));
        let both = read(&json!({ "daemon": { "hostnames": ["new"], "allowedHosts": ["old"] } }));
        assert_eq!(at(&both, "daemon.hostnames"), &text("new"));
        assert_eq!(at(&form, "daemon.relay.enabled"), &FieldValue::Flag(true));
        assert_eq!(at(&form, "log.file.rotate.maxFiles"), &text("5"));
        let any = read(&json!({ "daemon": { "hostnames": true } }));
        assert_eq!(at(&any, "daemon.hostnames"), &text("true"));
        let unknown = read(&json!({ "log": { "console": { "level": "loud" } } }));
        assert_eq!(
            at(&unknown, "log.console.level"),
            &text("info"),
            "the default"
        );
    }

    fn changed(path: &str, value: FieldValue) -> Result<Vec<Edit>, String> {
        let from = read(&json!({}));
        let mut to = from.clone();
        to.set(index(path), value);
        edits(&from, &to)
    }

    #[test]
    fn only_changed_fields_become_edits() {
        let form = read(&json!({}));
        assert_eq!(edits(&form, &form), Ok(vec![]));
        assert_eq!(
            changed("daemon.listen", text(" 0.0.0.0:6767 ")),
            Ok(vec![set_to("daemon.listen", json!("0.0.0.0:6767"))])
        );
        assert_eq!(
            changed("daemon.relay.enabled", FieldValue::Flag(true)),
            Ok(vec![]),
            "the default"
        );
        assert_eq!(
            changed("daemon.relay.enabled", FieldValue::Flag(false)),
            Ok(vec![set_to("daemon.relay.enabled", json!(false))])
        );
        assert_eq!(
            changed("daemon.listen", text("  ")),
            Ok(vec![]),
            "blank stays unset"
        );
    }

    #[test]
    fn emptied_fields_are_unset() {
        let from = read(&json!({ "worktrees": { "root": "/w" } }));
        let mut to = from.clone();
        to.set(index("worktrees.root"), text(" "));
        assert_eq!(
            edits(&from, &to),
            Ok(vec![Edit::Unset {
                path: "worktrees.root"
            }])
        );
    }

    #[test]
    fn text_that_looks_like_json_stays_a_string() {
        for value in ["6767", "true", "null", r#"["a"]"#, "-cache"] {
            let edits = changed("daemon.listen", text(value)).unwrap();
            assert_eq!(edits, [set_to("daemon.listen", json!(value))]);
            assert_eq!(
                edits[0].args(),
                [
                    "daemon",
                    "config",
                    "set",
                    "daemon.listen",
                    &json!(value).to_string()
                ],
                "JSON-quoted, without `--string`"
            );
        }
    }

    #[test]
    fn choices_must_be_an_option() {
        assert_eq!(
            changed("log.file.level", text("warn")),
            Ok(vec![set_to("log.file.level", json!("warn"))])
        );
        assert!(changed("log.file.level", text("loud")).is_err());
    }

    #[test]
    fn lists_become_json_arrays() {
        assert_eq!(
            changed("daemon.hostnames", text("a.test, b.test,")),
            Ok(vec![set_to(
                "daemon.hostnames",
                json!(["a.test", "b.test"])
            )])
        );
        assert_eq!(
            changed("daemon.hostnames", text("true")),
            Ok(vec![set_to("daemon.hostnames", json!(true))])
        );
        assert_eq!(
            changed("daemon.hostnames", text(" , ")),
            Ok(vec![Edit::Unset {
                path: "daemon.hostnames"
            }]),
            "no items"
        );
    }

    #[test]
    fn counts_must_be_positive() {
        assert!(changed("log.file.rotate.maxFiles", text("0")).is_err());
        assert!(changed("log.file.rotate.maxFiles", text("x")).is_err());
        assert_eq!(
            changed("log.file.rotate.maxFiles", text(" 3 ")),
            Ok(vec![set_to("log.file.rotate.maxFiles", json!(3))])
        );
    }

    #[test]
    #[should_panic(expected = "value of the wrong kind")]
    fn a_value_must_match_its_field() {
        read(&json!({})).set(index("daemon.relay.enabled"), text("true"));
    }

    #[test]
    fn edit_args_mirror_config_set() {
        let args = |value| set_to("p", value).args();
        let set = ["daemon", "config", "set", "p"];
        assert_eq!(args(json!("6767")), [&set[..], &[r#""6767""#]].concat());
        assert_eq!(args(json!("true")), [&set[..], &[r#""true""#]].concat());
        assert_eq!(args(json!("-cache")), [&set[..], &[r#""-cache""#]].concat());
        assert_eq!(args(json!(6767)), [&set[..], &["6767"]].concat());
        assert_eq!(args(json!(false)), [&set[..], &["false"]].concat());
        assert_eq!(
            args(json!(["a", "b c"])),
            [&set[..], &[r#"["a","b c"]"#]].concat()
        );
        assert_eq!(
            Edit::Unset {
                path: "worktrees.root"
            }
            .args(),
            ["daemon", "config", "unset", "worktrees.root"]
        );
    }

    #[test]
    fn enabling_a_flag() {
        let form = read(&json!({})).with_flag_on("features.webUi.enabled");
        assert_eq!(at(&form, "features.webUi.enabled"), &FieldValue::Flag(true));
        assert_eq!(
            edits(&read(&json!({})), &form),
            Ok(vec![set_to("features.webUi.enabled", json!(true))])
        );
    }

    #[test]
    fn groups_hold_every_field_once_in_order() {
        let form = read(&json!({}));
        let groups: Vec<(Group, Vec<usize>)> = form
            .groups()
            .map(|(group, entries)| (group, entries.map(|(i, _)| i).collect()))
            .collect();
        assert_eq!(
            groups.iter().map(|(g, _)| *g).collect::<Vec<_>>(),
            Group::ALL
        );
        let indices: Vec<usize> = groups.into_iter().flat_map(|(_, i)| i).collect();
        assert_eq!(indices, (0..FIELDS.len()).collect::<Vec<_>>());
        for (group, mut entries) in form.groups() {
            assert!(entries.all(|(i, e)| e.field.group == group && e.field == &FIELDS[i]));
        }
    }

    #[test]
    fn relay_and_tools_read_as_paseo_resolves_them() {
        let on = |form: &Form, path| at(form, path) == &FieldValue::Flag(true);
        let form = read(&json!({}));
        assert!(on(&form, "daemon.relay.enabled"), "omitted: on");
        assert!(on(&form, "daemon.tools.enabled"));
        assert!(!on(&read(&home::default_config()), "daemon.relay.enabled"));

        let tools = |config| on(&read(&config), "daemon.tools.enabled");
        assert!(!tools(json!({ "daemon": { "mcp": { "enabled": false } } })));
        assert!(!tools(
            json!({ "daemon": { "mcp": { "injectIntoAgents": false } } })
        ));
        assert!(tools(
            json!({ "daemon": { "mcp": { "enabled": true, "injectIntoAgents": true } } })
        ));
        assert!(
            tools(
                json!({ "daemon": { "tools": { "enabled": true }, "mcp": { "enabled": false } } })
            ),
            "the modern key wins"
        );
        assert!(!tools(
            json!({ "daemon": { "tools": { "enabled": false } } })
        ));
    }

    #[test]
    fn switching_tools_writes_the_modern_key_only() {
        let from = read(&json!({ "daemon": { "mcp": { "enabled": false } } }));
        let mut to = from.clone();
        to.set(index("daemon.tools.enabled"), FieldValue::Flag(true));
        assert_eq!(
            edits(&from, &to),
            Ok(vec![set_to("daemon.tools.enabled", json!(true))])
        );
    }

    #[test]
    fn edits_store_and_restore_values_exactly() {
        assert_eq!(set_to("p", json!("6767")).stored(), Some(&json!("6767")));
        assert_eq!(Edit::Unset { path: "p" }.stored(), None);
        for value in [
            json!("6767"),
            json!("true"),
            json!(true),
            json!(6767),
            json!(["a", "b c"]),
            json!({"k": 1}),
        ] {
            let restore = Edit::restoring("p", Some(&value));
            assert_eq!(restore.stored(), Some(&value), "restored exactly");
        }
        for (value, arg) in [("6767", r#""6767""#), ("-cache", r#""-cache""#)] {
            assert_eq!(
                Edit::restoring("p", Some(&json!(value))).args(),
                ["daemon", "config", "set", "p", arg],
                "restored as a JSON string, never an option or a number"
            );
        }
        assert_eq!(Edit::restoring("p", None), Edit::Unset { path: "p" });
    }

    /// Outputs of paseo v0.22.0, verbatim, and shapes it never prints.
    #[test]
    fn set_results_are_validated() {
        let live = r#"{"action":"saved","requestId":"476a","appliedPaths":["daemon.tools.enabled"],
            "restartRequiredPaths":["features.webUi.enabled"],"overrideControlledPaths":[]}"#;
        assert_eq!(
            SetResult::parse(live).unwrap(),
            SetResult::Live(Reloaded {
                applied_paths: vec!["daemon.tools.enabled".into()],
                restart_required_paths: vec!["features.webUi.enabled".into()],
                override_controlled_paths: vec![],
            })
        );
        let stored = r#"{"action":"saved","applied":false,
            "message":"Saved; not applied to a running daemon","nextCommand":"paseo daemon start"}"#;
        assert_eq!(SetResult::parse(stored).unwrap(), SetResult::Stored);
        let paths = r#""appliedPaths":[],"restartRequiredPaths":[],"overrideControlledPaths":[]"#;
        for unrecognised in [
            "{}".to_string(),
            r#"{"action":"saved"}"#.into(),
            r#"{"action":"saved","applied":true}"#.into(),
            r#"{"action":"saved","applied":null}"#.into(),
            format!(r#"{{"action":"saved","applied":null,{paths}}}"#),
            format!(r#"{{"action":"saved","applied":false,{paths}}}"#),
            r#"{"action":"saved","applied":false,"appliedPaths":[]}"#.into(),
            r#"{"action":"saved","applied":false,"restartRequiredPaths":null}"#.into(),
            r#"{"action":"saved","appliedPaths":[],"restartRequiredPaths":[]}"#.into(),
            r#"{"action":"saved","appliedPaths":[],"restartRequiredPaths":[],"overrideControlledPaths":null}"#.into(),
            format!(r#"{{"action":"other",{paths}}}"#),
            r#"{"action":"other","applied":false}"#.into(),
            "not json".into(),
        ] {
            assert!(SetResult::parse(&unrecognised).is_err(), "{unrecognised}");
        }
    }

    fn live(restart: &[&str], overridden: &[&str]) -> SetResult {
        let owned = |paths: &[&str]| paths.iter().map(|p| p.to_string()).collect();
        SetResult::Live(Reloaded {
            applied_paths: vec![],
            restart_required_paths: owned(restart),
            override_controlled_paths: owned(overridden),
        })
    }

    fn saved(results: Vec<SetResult>) -> Saved {
        let mut saved = Saved::default();
        results.into_iter().for_each(|r| saved.add(r));
        saved
    }

    #[test]
    fn save_outcomes() {
        let applied = saved(vec![live(&[], &[])]);
        assert_eq!(applied.message(), "Saved and applied.");
        assert!(applied.live && !applied.restart_needed());

        let restart = saved(vec![live(&["daemon.listen"], &[])]);
        assert!(restart.restart_needed());
        assert_eq!(
            restart.message(),
            "Saved. A daemon restart is needed for: daemon.listen."
        );

        let overridden = saved(vec![live(&[], &["daemon.relay.enabled"])]);
        assert!(!overridden.restart_needed());
        let message = overridden.message();
        assert!(
            message.starts_with("Saved.\n")
                && message.contains("PASEO_* variables or flags) decide daemon.relay.enabled"),
            "not \"applied\": {message}"
        );

        let stopped = saved(vec![SetResult::Stored]);
        assert!(!stopped.live && !stopped.restart_needed());
        assert!(stopped.message().contains("No running daemon took it"));
    }

    /// Each reload re-reads the whole file and recomputes the restart set, so the latest
    /// report stands; one edit that reached no daemon does not hide the others' reports.
    #[test]
    fn the_latest_reload_decides() {
        let restart = saved(vec![
            live(&["daemon.listen", "features.webUi.enabled"], &[]),
            live(&["daemon.listen"], &[]),
        ]);
        assert_eq!(
            restart.restart_required,
            ["daemon.listen"],
            "replaced, not merged"
        );

        let started = saved(vec![SetResult::Stored, live(&["daemon.listen"], &[])]);
        assert!(started.live && started.restart_needed(), "{started:?}");

        let lost = saved(vec![
            live(&["daemon.listen"], &["daemon.relay.enabled"]),
            SetResult::Stored,
        ]);
        assert!(!lost.live && !lost.restart_needed());
        assert_eq!(lost.override_controlled, ["daemon.relay.enabled"]);
        assert!(lost.message().contains("decide daemon.relay.enabled"));

        let overrides = saved(vec![live(&[], &["a"]), live(&[], &["b", "a"])]);
        assert_eq!(overrides.override_controlled, ["a", "b"]);
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Step {
        Live,
        Stored,
        /// Refused before writing, as for an invalid value.
        Reject,
        /// Written, then the daemon failed to reload it (`CONFIG_SAVED_RELOAD_FAILED`).
        ReloadFails,
    }

    /// paseo as `config set/unset` behaves: validate, write `config.json` (normalized, as
    /// paseo rewrites it), then reload.
    struct Fake<F> {
        disk: Value,
        log: Vec<String>,
        step: F,
        /// The read (counting from 1) after which `config.json` is unreadable.
        unreadable_after: Option<usize>,
        reads: usize,
        stopped: bool,
    }

    fn fake<F: FnMut(&Edit, &mut Value) -> Step>(disk: Value, step: F) -> Fake<F> {
        Fake {
            disk,
            log: vec![],
            step,
            unreadable_after: None,
            reads: 0,
            stopped: false,
        }
    }

    fn put(config: &mut Value, path: &str, value: Option<Value>) {
        let (parents, key) = path.rsplit_once('.').unwrap_or(("", path));
        let mut node = config;
        for part in parents.split('.').filter(|p| !p.is_empty()) {
            node = node
                .as_object_mut()
                .unwrap()
                .entry(part)
                .or_insert(json!({}));
        }
        let object = node.as_object_mut().unwrap();
        match value {
            Some(value) => drop(object.insert(key.into(), value)),
            None => drop(object.remove(key)),
        }
    }

    impl<F: FnMut(&Edit, &mut Value) -> Step> Paseo for Fake<F> {
        fn read(&mut self) -> anyhow::Result<Value> {
            self.reads += 1;
            if self.unreadable_after.is_some_and(|n| self.reads > n) {
                anyhow::bail!("unreadable");
            }
            Ok(self.disk.clone())
        }

        fn run(&mut self, edit: &Edit) -> anyhow::Result<SetResult> {
            self.log.push(match edit.stored() {
                Some(value) => format!("{}={value}", edit.path()),
                None => format!("{} unset", edit.path()),
            });
            let step = (self.step)(edit, &mut self.disk);
            if step == Step::Reject {
                anyhow::bail!("rejected");
            }
            self.disk = as_paseo_reads(self.disk.take());
            put(&mut self.disk, edit.path(), edit.stored().cloned());
            match step {
                Step::Live => Ok(live(&[], &[])),
                Step::Stored => Ok(SetResult::Stored),
                _ => anyhow::bail!("Saved; reload failed (CONFIG_SAVED_RELOAD_FAILED)"),
            }
        }

        fn stopped(&mut self) -> bool {
            self.stopped
        }
    }

    fn set(path: &'static str, value: &str) -> Edit {
        set_to(path, json!(value))
    }

    fn before() -> Value {
        json!({ "version": 1, "a": "old", "b": "old", "c": "old", "other": 1 })
    }

    /// The first run of `failing` gets `first`, every other run is live.
    fn failing_once(failing: &'static str, first: Step) -> impl FnMut(&Edit, &mut Value) -> Step {
        let mut failed = false;
        move |edit, _| {
            if edit.path() == failing && !failed {
                failed = true;
                first
            } else {
                Step::Live
            }
        }
    }

    const RESTORED: Rollback = Rollback::Restored {
        daemon_in_sync: true,
    };

    #[test]
    fn a_save_runs_every_edit() {
        let mut paseo = fake(before(), |_, _| Step::Live);
        let result = save(&mut paseo, &[set("a", "new"), Edit::Unset { path: "b" }]);
        assert_eq!(result.unwrap(), saved(vec![live(&[], &[])]));
        assert_eq!(paseo.log, [r#"a="new""#, "b unset"]);
        assert_eq!(paseo.disk["a"], "new");
        assert!(paseo.disk.get("b").is_none());
    }

    #[test]
    fn an_edit_refused_before_writing_leaves_everything_untouched() {
        let mut paseo = fake(before(), failing_once("a", Step::Reject));
        let failed = save(&mut paseo, &[set("a", "new"), set("b", "new")]).unwrap_err();
        assert_eq!(failed.rollback, Rollback::Untouched);
        assert_eq!(paseo.log, [r#"a="new""#], "nothing to undo, nothing run");
        assert_eq!(paseo.disk, before());
        let message = failed.message();
        assert!(
            message.starts_with("Nothing was saved: rejected"),
            "{message}"
        );
        assert!(!failed.form_is_stale());
    }

    /// `CONFIG_SAVED_RELOAD_FAILED`: paseo exits 1 with the edit already on disk.
    #[test]
    fn a_failed_edit_that_was_written_is_put_back() {
        let mut paseo = fake(before(), failing_once("a", Step::ReloadFails));
        let failed = save(&mut paseo, &[set("a", "new"), set("b", "new")]).unwrap_err();
        assert_eq!(failed.rollback, RESTORED);
        assert_eq!(paseo.log, [r#"a="new""#, r#"a="old""#]);
        assert_eq!(paseo.disk, before());
        assert!(failed.message().ends_with("put back as it was."));
    }

    #[test]
    fn a_later_failure_undoes_the_earlier_edits_and_itself_newest_first() {
        let mut paseo = fake(before(), failing_once("b", Step::ReloadFails));
        let edits = [set("a", "new"), Edit::Unset { path: "b" }, set("c", "new")];
        let failed = save(&mut paseo, &edits).unwrap_err();
        assert_eq!(failed.rollback, RESTORED);
        assert_eq!(
            paseo.log,
            [r#"a="new""#, "b unset", r#"b="old""#, r#"a="old""#]
        );
        assert_eq!(paseo.disk, before());
    }

    #[test]
    fn a_key_that_was_absent_is_unset_again() {
        let mut paseo = fake(
            json!({ "version": 1 }),
            failing_once("n.k", Step::ReloadFails),
        );
        let failed = save(&mut paseo, &[set("n.k", "new")]).unwrap_err();
        assert_eq!(failed.rollback, RESTORED);
        assert_eq!(paseo.log.last().unwrap(), "n.k unset");
        assert!(lookup(&paseo.disk, "n.k").is_none());
    }

    #[test]
    fn a_restore_whose_reload_fails_still_counts_once_read_back() {
        // Every run fails to reload, the restore included, but each was written.
        let mut paseo = fake(before(), |_, _| Step::ReloadFails);
        let failed = save(&mut paseo, &[set("a", "new")]).unwrap_err();
        let unsynced = Rollback::Restored {
            daemon_in_sync: false,
        };
        assert_eq!(failed.rollback, unsynced);
        assert_eq!(paseo.disk, before());
        assert!(failed
            .message()
            .contains("may still use some of the new values"));
        assert!(!failed.form_is_stale());
    }

    /// `applied: false` is also what paseo prints when it cannot reach a running daemon, so
    /// only the lock can vouch for a restore that no daemon reloaded.
    #[test]
    fn a_restore_no_daemon_reloaded_counts_only_if_none_runs() {
        let steps = || {
            let mut runs = 0;
            move |_: &Edit, _: &mut Value| {
                runs += 1;
                if runs == 1 {
                    Step::ReloadFails
                } else {
                    Step::Stored
                }
            }
        };
        let mut paseo = fake(before(), steps());
        let failed = save(&mut paseo, &[set("a", "new")]).unwrap_err();
        assert_eq!(
            failed.rollback,
            Rollback::Restored {
                daemon_in_sync: false
            },
            "a daemon may be running"
        );

        let mut paseo = fake(before(), steps());
        paseo.stopped = true;
        let failed = save(&mut paseo, &[set("a", "new")]).unwrap_err();
        assert_eq!(failed.rollback, RESTORED, "the lock says none runs");
        assert_eq!(paseo.disk, before());
    }

    #[test]
    fn a_restore_that_is_not_written_is_reported() {
        let mut runs = 0;
        let mut paseo = fake(before(), move |_, _| {
            runs += 1;
            match runs {
                1 => Step::Live,
                2 => Step::ReloadFails,
                _ => Step::Reject,
            }
        });
        let failed = save(&mut paseo, &[set("a", "new"), set("b", "new")]).unwrap_err();
        assert_eq!(
            failed.rollback,
            Rollback::Incomplete {
                paths: vec!["a", "b"],
                daemon_in_sync: false
            }
        );
        assert!(failed.form_is_stale());
        let message = failed.message();
        assert!(
            message.starts_with("Saving failed: ")
                && message.contains("changed: a, b.")
                && message.contains("may still use some of the new values"),
            "{message}"
        );
    }

    #[test]
    fn other_writers_changes_are_kept() {
        // While `b` is being saved someone else edits `other` and `a`.
        let mut paseo = fake(before(), |edit, disk| {
            if edit.path() == "b" && edit.stored() == Some(&json!("new")) {
                put(disk, "other", Some(json!(2)));
                put(disk, "a", Some(json!("theirs")));
                Step::ReloadFails
            } else {
                Step::Live
            }
        });
        let failed = save(&mut paseo, &[set("a", "new"), set("b", "new")]).unwrap_err();
        assert_eq!(paseo.disk["other"], 2, "an unrelated key is not reverted");
        assert_eq!(
            paseo.disk["a"], "theirs",
            "nor is a newer value of an edited one"
        );
        assert_eq!(paseo.disk["b"], "old");
        assert_eq!(
            failed.rollback,
            Rollback::Incomplete {
                paths: vec!["a"],
                daemon_in_sync: true
            }
        );
    }

    /// Ownership is checked again right before each restore, not once for all of them.
    #[test]
    fn a_change_made_while_rolling_back_is_not_overwritten() {
        let mut paseo = fake(before(), |edit, disk| match edit.stored() {
            Some(v) if edit.path() == "c" && v == "new" => Step::ReloadFails,
            // While `c` is put back, someone else edits `a`, which this save also wrote.
            Some(v) if edit.path() == "c" && v == "old" => {
                put(disk, "a", Some(json!("theirs")));
                Step::Live
            }
            _ => Step::Live,
        });
        let edits = [set("a", "new"), set("b", "new"), set("c", "new")];
        let failed = save(&mut paseo, &edits).unwrap_err();
        assert_eq!(paseo.disk["a"], "theirs");
        assert_eq!(
            (&paseo.disk["b"], &paseo.disk["c"]),
            (&json!("old"), &json!("old"))
        );
        assert!(
            !paseo.log.iter().any(|entry| entry == r#"a="old""#),
            "{:?}",
            paseo.log
        );
        assert_eq!(
            failed.rollback,
            Rollback::Incomplete {
                paths: vec!["a"],
                daemon_in_sync: true
            }
        );
    }

    #[test]
    fn an_unreadable_config_after_a_failure_is_not_taken_for_rolled_back() {
        // Unreadable before the restore: nothing is written blind.
        let mut paseo = fake(before(), failing_once("a", Step::ReloadFails));
        paseo.unreadable_after = Some(1);
        let failed = save(&mut paseo, &[set("a", "new")]).unwrap_err();
        assert_eq!(paseo.log, [r#"a="new""#]);
        let incomplete = Rollback::Incomplete {
            paths: vec!["a"],
            daemon_in_sync: false,
        };
        assert_eq!(failed.rollback, incomplete);

        // Restored, but the read-back fails: not verified.
        let mut paseo = fake(before(), failing_once("a", Step::ReloadFails));
        paseo.unreadable_after = Some(2);
        let failed = save(&mut paseo, &[set("a", "new")]).unwrap_err();
        assert_eq!(paseo.log.len(), 2, "restored");
        let incomplete = Rollback::Incomplete {
            paths: vec!["a"],
            daemon_in_sync: true,
        };
        assert_eq!(failed.rollback, incomplete);
    }

    fn hostnames(config: &Value) -> Option<&Value> {
        lookup(config, "daemon.hostnames")
    }

    /// paseo folds a legacy `daemon.allowedHosts` into `daemon.hostnames` on every save, so a
    /// rollback must restore the list as `hostnames`, not unset it.
    #[test]
    fn a_legacy_host_list_survives_a_rollback_of_changing_it() {
        let legacy = json!({ "daemon": { "allowedHosts": ["a.test"] }, "b": "old" });
        let mut paseo = fake(legacy.clone(), failing_once("b", Step::ReloadFails));
        let edits = [
            set_to("daemon.hostnames", json!(["b.test"])),
            set("b", "new"),
        ];
        let failed = save(&mut paseo, &edits).unwrap_err();
        assert_eq!(failed.rollback, RESTORED);
        assert_eq!(hostnames(&paseo.disk), Some(&json!(["a.test"])));
        assert_eq!(read(&paseo.disk), read(&legacy));
    }

    #[test]
    fn a_legacy_host_list_survives_a_rollback_of_clearing_it() {
        let legacy = json!({ "daemon": { "allowedHosts": ["a.test"] }, "b": "old" });
        let mut paseo = fake(legacy.clone(), failing_once("b", Step::ReloadFails));
        let edits = [Edit::Unset {
            path: "daemon.hostnames",
        }];
        let edits = [&edits[..], &[set("b", "new")]].concat();
        let failed = save(&mut paseo, &edits).unwrap_err();
        assert_eq!(failed.rollback, RESTORED);
        assert_eq!(
            paseo.log,
            [
                "daemon.hostnames unset",
                r#"b="new""#,
                r#"b="old""#,
                r#"daemon.hostnames=["a.test"]"#
            ]
        );
        assert_eq!(hostnames(&paseo.disk), Some(&json!(["a.test"])));
        assert_eq!(read(&paseo.disk), read(&legacy));
    }

    #[test]
    fn a_legacy_host_list_paseo_merely_rewrote_is_left_alone() {
        let legacy = json!({ "daemon": { "allowedHosts": ["a.test"] }, "b": "old" });
        let mut paseo = fake(legacy, failing_once("b", Step::ReloadFails));
        let failed = save(&mut paseo, &[set("b", "new")]).unwrap_err();
        assert_eq!(failed.rollback, RESTORED);
        assert_eq!(paseo.log, [r#"b="new""#, r#"b="old""#]);
        assert_eq!(hostnames(&paseo.disk), Some(&json!(["a.test"])));
    }

    #[test]
    fn a_stopped_daemon_saves_without_applying() {
        let mut paseo = fake(before(), |_, _| Step::Stored);
        let result = save(&mut paseo, &[set("a", "new")]).unwrap();
        assert!(!result.live);
    }
}

#[cfg(test)]
mod interop {
    use super::*;
    use crate::config::Settings;

    /// Needs a running daemon on a scratch home (docs/development.md):
    /// `PASEO_TRAY_TEST_HOME=/tmp/scratch cargo test -- --ignored daemon_config::interop`
    fn scratch() -> Cli {
        let home = std::env::var("PASEO_TRAY_TEST_HOME").expect("PASEO_TRAY_TEST_HOME");
        Cli::new(&Settings {
            home: Some(home.into()),
            ..Settings::default()
        })
        .unwrap()
    }

    /// Puts the scratch home's `config.json` back byte for byte however the test ends, a
    /// panic included, and has the daemon reload it.
    struct Restore<'a> {
        cli: &'a Cli,
        text: String,
    }

    impl<'a> Restore<'a> {
        fn new(cli: &'a Cli) -> Self {
            let text = std::fs::read_to_string(cli.home().join(home::CONFIG))
                .expect("the scratch home has a config.json");
            Restore { cli, text }
        }
    }

    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            let path = self.cli.home().join(home::CONFIG);
            if std::fs::read_to_string(&path).ok().as_deref() != Some(self.text.as_str()) {
                let _ = crate::fsutil::write_atomically(&path, &self.text);
                let _ = reload(self.cli);
            }
        }
    }

    /// The CLI, with a note of each edit run and how it went.
    struct Logged<'a> {
        cli: &'a Cli,
        log: Vec<String>,
    }

    impl Paseo for Logged<'_> {
        fn read(&mut self) -> anyhow::Result<Value> {
            Paseo::read(&mut self.cli)
        }

        fn run(&mut self, edit: &Edit) -> anyhow::Result<SetResult> {
            let result = Paseo::run(&mut self.cli, edit);
            let how = match &result {
                Ok(SetResult::Live(_)) => "live",
                Ok(SetResult::Stored) => "stored",
                Err(_) => "failed",
            };
            self.log.push(format!("{} {how}", edit.path()));
            result
        }

        fn stopped(&mut self) -> bool {
            Paseo::stopped(&mut self.cli)
        }
    }

    fn index(path: &str) -> usize {
        FIELDS.iter().position(|f| f.path == path).unwrap()
    }

    fn change(before: &Form, values: Vec<(&str, FieldValue)>) -> Vec<Edit> {
        let mut to = before.clone();
        for (path, value) in values {
            to.set(index(path), value);
        }
        edits(before, &to).unwrap()
    }

    fn flipped(form: &Form, path: &str) -> bool {
        form.0[index(path)].value != FieldValue::Flag(true)
    }

    fn flip(form: &Form, path: &'static str) -> (&'static str, FieldValue) {
        (path, FieldValue::Flag(flipped(form, path)))
    }

    #[test]
    #[ignore]
    fn relay_and_tools_apply_live_but_address_and_webui_need_a_restart() {
        let cli = scratch();
        let _restore = Restore::new(&cli);
        let current = || read(&home::ConfigDocument::read(cli.home()).unwrap().into_value());
        let before = current();
        let saved = apply(
            &cli,
            &change(
                &before,
                vec![
                    flip(&before, "daemon.relay.enabled"),
                    flip(&before, "daemon.tools.enabled"),
                ],
            ),
        )
        .unwrap();
        assert!(saved.live && !saved.restart_needed(), "{saved:?}");
        let saved = apply(
            &cli,
            &change(
                &current(),
                vec![
                    flip(&before, "features.webUi.enabled"),
                    ("daemon.listen", FieldValue::Text("127.0.0.1:6797".into())),
                ],
            ),
        )
        .unwrap();
        assert!(
            saved.restart_required.iter().any(|p| p == "daemon.listen"),
            "{saved:?}"
        );
        apply(&cli, &edits(&current(), &before).unwrap()).unwrap();
        assert_eq!(current(), before);
    }

    /// An extra listen address paseo cannot parse passes `config set`'s validation, is
    /// written, and then fails the daemon's reload: `CONFIG_SAVED_RELOAD_FAILED`. It comes
    /// second, after an edit that succeeds, so both are rolled back.
    #[test]
    #[ignore]
    fn a_save_whose_reload_fails_is_rolled_back() {
        let cli = scratch();
        let _restore = Restore::new(&cli);
        let config = || {
            home::ConfigDocument::read(cli.home())
                .map(|config| as_paseo_reads(config.into_value()))
                .unwrap()
        };
        let before = config();
        let form = read(&before);
        let listen = lookup(&before, "daemon.listen").and_then(Value::as_str);
        let listen = listen.expect("set daemon.listen on the scratch home");
        let edits = [
            Edit::Set {
                path: "daemon.autoArchiveAfterMerge",
                value: flipped(&form, "daemon.autoArchiveAfterMerge").into(),
            },
            Edit::Set {
                path: "daemon.listen",
                value: format!("{listen}, bogus").into(),
            },
        ];
        let mut paseo = Logged {
            cli: &cli,
            log: vec![],
        };
        let failed = save(&mut paseo, &edits).unwrap_err();
        let message = failed.message();
        assert!(message.contains("CONFIG_SAVED_RELOAD_FAILED"), "{message}");
        assert_eq!(
            paseo.log,
            [
                "daemon.autoArchiveAfterMerge live",
                "daemon.listen failed",
                "daemon.listen live",
                "daemon.autoArchiveAfterMerge live",
            ]
        );
        assert_eq!(
            failed.rollback,
            Rollback::Restored {
                daemon_in_sync: true
            }
        );
        // Not `assert_eq!`: a failure would print config.json, password hash and all.
        assert!(
            config() == before,
            "config.json differs from before the save"
        );
    }
}
