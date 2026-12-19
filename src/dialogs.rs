//! Slint dialogs. Each `open` builds a fresh window, wires its callbacks, and returns the
//! handle (the caller keeps it alive). Dialogs only present: a change to the daemon is
//! sent to `state::update` as a request, and its outcome comes back through a presenter.
//! Blocking reads run on worker threads and report back through the event loop.

use crate::{
    actions::{External, LifecycleCommand},
    app::send,
    autostart::{self, LaunchAtLogin},
    cli::Cli,
    config::{PollInterval, Settings},
    daemon_config::{self, Entry, FieldValue, Form, Kind},
    home,
    pairing::{self, Offer},
    password::{self, Password},
    state::{Event, Mutation, MutationKind, TargetId},
    view::DialogView,
    DaemonDialog, FieldKind, FieldRow, GroupRow, PairDialog, PasswordDialog, SettingsDialog,
};
use anyhow::Result;
use slint::{
    ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
};
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    thread,
};

/// A dialog that acts on one daemon. Everything it sends names its target, so a click
/// that arrives after a switch cannot reach the next daemon; `app` closes it on a switch
/// and renders the mutation slot into it after every event.
pub trait Bound {
    /// The mutation the dialog asks for, whose progress it shows.
    const KIND: MutationKind;
    fn target(&self) -> TargetId;
    fn render(&self, view: DialogView);
    fn close(&self);
}

fn request(target: TargetId, mutation: Mutation) {
    let _ = send(Event::Request { target, mutation });
}

fn restart(target: TargetId) -> impl Fn() + 'static {
    move || request(target, Mutation::Command(LifecycleCommand::Restart))
}

// ---- password ---------------------------------------------------------------

pub struct PasswordWindow {
    target: TargetId,
    dialog: PasswordDialog,
}

impl PasswordWindow {
    pub fn open(target: TargetId) -> Result<PasswordWindow> {
        let dialog = PasswordDialog::new()?;
        dialog.on_dismiss(close_on(&dialog));
        dialog.on_restart_daemon(restart(target));
        let weak = dialog.as_weak();
        dialog.on_submit(move |password, confirm| {
            let Some(dialog) = weak.upgrade() else { return };
            match validate_password(&password, &confirm) {
                Ok(password) => {
                    dialog.set_message(SharedString::new());
                    request(target, Mutation::SavePassword(password));
                }
                Err(problem) => dialog.set_message(problem.into()),
            }
        });
        dialog.show()?;
        Ok(PasswordWindow { target, dialog })
    }

    /// Shows the outcome of a save, if the dialog is still there.
    pub fn presenter(&self) -> impl FnOnce(Result<password::Outcome>) + Send + 'static {
        let weak = self.dialog.as_weak();
        move |result| {
            let _ = weak.upgrade_in_event_loop(move |dialog| finish_password(&dialog, result));
        }
    }
}

impl Bound for PasswordWindow {
    const KIND: MutationKind = MutationKind::SavePassword;

    fn target(&self) -> TargetId {
        self.target
    }

    fn render(&self, view: DialogView) {
        self.dialog.set_busy(view.busy);
        self.dialog.set_idle(view.idle);
    }

    fn close(&self) {
        let _ = self.dialog.hide();
    }
}

fn finish_password(dialog: &PasswordDialog, result: Result<password::Outcome>) {
    dialog.set_password(SharedString::new());
    dialog.set_confirm(SharedString::new());
    match result {
        Ok(outcome) => {
            dialog.set_success(true);
            dialog.set_restart_needed(outcome.restart_needed());
            dialog.set_message(outcome.message().into());
        }
        Err(e) => dialog.set_message(format!("{e:#}").into()),
    }
}

fn validate_password(password: &str, confirm: &str) -> Result<Password, &'static str> {
    let checked = Password::new(password.to_owned())?;
    if password == confirm {
        Ok(checked)
    } else {
        Err("Passwords do not match")
    }
}

// ---- pairing ----------------------------------------------------------------

/// An offer as fetched, with its QR code. The pixel buffer is `Send`; the `Image` wrapping
/// it is built on the UI thread.
pub type Fetched = Result<(Offer, Option<SharedPixelBuffer<Rgba8Pixel>>)>;

pub fn fetch_offer(cli: &Cli, enable_relay: bool) -> Fetched {
    pairing::fetch(cli, enable_relay).and_then(|offer| match offer {
        Offer::Ready { url } => pairing::qr_pixels(&url).map(|qr| (Offer::Ready { url }, Some(qr))),
        Offer::RelayDisabled => Ok((Offer::RelayDisabled, None)),
    })
}

pub struct PairWindow {
    target: TargetId,
    dialog: PairDialog,
    /// The newest request's ticket: see `presenter`.
    latest: Arc<AtomicU64>,
}

impl PairWindow {
    /// Opens the dialog and fetches an offer, read-only, outside the mutation slot.
    pub fn open(cli: Cli, target: TargetId) -> Result<PairWindow> {
        let dialog = PairDialog::new()?;
        dialog.on_dismiss(close_on(&dialog));
        dialog.on_enable_relay(move || request(target, Mutation::EnableRelay));
        dialog.show()?;
        let window = PairWindow {
            target,
            dialog,
            latest: Arc::default(),
        };
        let present = window.presenter();
        thread::spawn(move || present(fetch_offer(&cli, false)));
        Ok(window)
    }

    /// Starts a request: shows the dialog loading, and returns what shows its offer. Each
    /// request takes a ticket, and an offer is shown only if its ticket is still the newest,
    /// so a slow earlier request cannot overwrite a later one.
    pub fn presenter(&self) -> impl FnOnce(Fetched) + Send + 'static {
        let ticket = self.latest.fetch_add(1, Ordering::SeqCst) + 1;
        self.dialog.set_loading(true);
        self.dialog.set_message(SharedString::new());
        let (weak, latest) = (self.dialog.as_weak(), self.latest.clone());
        move |fetched| {
            let _ = weak.upgrade_in_event_loop(move |dialog| {
                if latest.load(Ordering::SeqCst) == ticket {
                    show_offer(&dialog, fetched);
                }
            });
        }
    }
}

impl Bound for PairWindow {
    const KIND: MutationKind = MutationKind::EnableRelay;

    fn target(&self) -> TargetId {
        self.target
    }

    /// Progress shows as loading, which every request sets.
    fn render(&self, view: DialogView) {
        self.dialog.set_idle(view.idle);
    }

    fn close(&self) {
        let _ = self.dialog.hide();
    }
}

fn show_offer(dialog: &PairDialog, fetched: Fetched) {
    dialog.set_loading(false);
    dialog.set_needs_relay(false);
    dialog.set_message_is_error(false);
    dialog.set_url(SharedString::new());
    match fetched {
        Ok((Offer::Ready { url }, qr)) => {
            dialog.set_url(url.into());
            dialog.set_qr(qr.map(Image::from_rgba8).unwrap_or_default());
            dialog.set_message(SharedString::new());
        }
        Ok((Offer::RelayDisabled, _)) => {
            dialog.set_needs_relay(true);
            dialog.set_message(
                format!(
                    "Pairing goes through the Paseo relay, which is disabled for this daemon. \
                     Enabling it changes the daemon's config. More: {}",
                    pairing::RELAY_DOCS_URL
                )
                .into(),
            );
        }
        Err(e) => {
            dialog.set_message_is_error(true);
            dialog.set_message(format!("{e:#}").into());
        }
    }
}

// ---- daemon settings --------------------------------------------------------

pub struct DaemonWindow {
    target: TargetId,
    dialog: DaemonDialog,
}

impl DaemonWindow {
    pub fn open(cli: Cli, target: TargetId, enable_web_ui: bool) -> Result<DaemonWindow> {
        let dialog = DaemonDialog::new()?;
        dialog.on_dismiss(close_on(&dialog));
        dialog.on_open_config(move || {
            let external = External::DaemonConfig;
            let _ = send(Event::OpenExternal { target, external });
        });
        dialog.on_restart_daemon(restart(target));
        dialog.show()?;
        // Reading `config.json` waits on the disk: the dialog shows it is loading meanwhile.
        let weak = dialog.as_weak();
        thread::spawn(move || {
            let form = home::ConfigDocument::read(cli.home())
                .map(|config| daemon_config::read(&config.into_value()));
            let _ = weak.upgrade_in_event_loop(move |dialog| {
                load_daemon(&dialog, form, target, enable_web_ui)
            });
        });
        Ok(DaemonWindow { target, dialog })
    }

    /// Shows the outcome of a save, if the dialog is still there.
    pub fn presenter(
        &self,
    ) -> impl FnOnce(Result<daemon_config::Saved, daemon_config::Failed>) + Send + 'static {
        let weak = self.dialog.as_weak();
        move |result| {
            let _ = weak.upgrade_in_event_loop(move |dialog| finish_daemon(&dialog, result));
        }
    }
}

impl Bound for DaemonWindow {
    const KIND: MutationKind = MutationKind::ApplyConfig;

    fn target(&self) -> TargetId {
        self.target
    }

    fn render(&self, view: DialogView) {
        self.dialog.set_busy(view.busy);
        self.dialog.set_idle(view.idle);
    }

    fn close(&self) {
        let _ = self.dialog.hide();
    }
}

/// Fills the form from the config as read and wires the callbacks that need it.
fn load_daemon(dialog: &DaemonDialog, result: Result<Form>, target: TargetId, enable_web_ui: bool) {
    let initial = match result {
        Ok(form) => form,
        Err(e) => {
            dialog.set_loading(false);
            dialog.set_failed(true);
            dialog.set_message(format!("{e:#}").into());
            return;
        }
    };
    let wanted = if enable_web_ui {
        initial.clone().with_flag_on("features.webUi.enabled")
    } else {
        initial.clone()
    };
    let groups: Vec<GroupRow> = wanted
        .groups()
        .map(|(group, entries)| GroupRow {
            title: group.title().into(),
            fields: ModelRc::new(VecModel::from_iter(
                entries.map(|(id, entry)| field_row(id, entry)),
            )),
        })
        .collect();
    dialog.set_groups(ModelRc::new(VecModel::from(groups)));
    dialog.set_loading(false);

    let state = Rc::new(RefCell::new(wanted));
    dialog.on_text_edited({
        let state = state.clone();
        move |id, text| {
            state
                .borrow_mut()
                .set(id as usize, FieldValue::Text(text.into()))
        }
    });
    dialog.on_flag_toggled({
        let state = state.clone();
        move |id, on| state.borrow_mut().set(id as usize, FieldValue::Flag(on))
    });
    let weak = dialog.as_weak();
    dialog.on_save(move || {
        let Some(dialog) = weak.upgrade() else { return };
        let wanted = state.borrow().clone();
        let edits = match daemon_config::edits(&initial, &wanted) {
            Ok(edits) => edits,
            Err(problem) => return dialog.set_message(problem.into()),
        };
        if edits.is_empty() {
            let _ = dialog.hide();
            return;
        }
        dialog.set_message(SharedString::new());
        request(target, Mutation::ApplyConfig(edits));
    });
}

fn field_row(id: usize, entry: &Entry) -> FieldRow {
    let field = entry.field;
    let (kind, options): (FieldKind, Vec<SharedString>) = match field.kind {
        Kind::Flag { .. } => (FieldKind::Checkbox, vec![]),
        Kind::Choice { options, .. } => (
            FieldKind::Choice,
            options.iter().map(|o| (*o).into()).collect(),
        ),
        Kind::Text | Kind::List | Kind::Count => (FieldKind::Text, vec![]),
    };
    let (text, checked) = match &entry.value {
        FieldValue::Text(text) => (text.as_str().into(), false),
        FieldValue::Flag(on) => (SharedString::new(), *on),
    };
    FieldRow {
        id: id as i32,
        label: field.label.into(),
        hint: field.hint.into(),
        kind,
        text,
        checked,
        options: ModelRc::new(VecModel::from(options)),
        restart: field.restart,
    }
}

fn finish_daemon(
    dialog: &DaemonDialog,
    result: Result<daemon_config::Saved, daemon_config::Failed>,
) {
    match result {
        Ok(saved) => {
            dialog.set_success(true);
            dialog.set_restart_needed(saved.restart_needed());
            dialog.set_message(saved.message().into());
        }
        // The form no longer matches config.json: close it rather than save it again.
        Err(failed) if failed.form_is_stale() => {
            dialog.set_failed(true);
            dialog.set_message(failed.message().into());
        }
        Err(failed) => dialog.set_message(failed.message().into()),
    }
}

// ---- settings ---------------------------------------------------------------

pub fn open_settings(current: &Settings, launch_at_login: LaunchAtLogin) -> Result<SettingsDialog> {
    let dialog = SettingsDialog::new()?;
    dialog.set_cli_path(path_text(&current.cli_path));
    dialog.set_home(path_text(&current.home));
    dialog.set_poll_interval(current.poll_interval.to_string().into());
    dialog.set_auto_start(current.auto_start_daemon);
    dialog.set_auto_stop(current.auto_stop_daemon);
    dialog.set_launch_at_login(launch_at_login != LaunchAtLogin::Off);
    dialog.set_supports_launch_as_admin(autostart::supports_admin());
    dialog.set_launch_as_admin(launch_at_login == LaunchAtLogin::Admin);
    dialog.on_dismiss(close_on(&dialog));
    let weak = dialog.as_weak();
    dialog.on_save(move || {
        let Some(dialog) = weak.upgrade() else { return };
        let form = SettingsForm {
            cli_path: dialog.get_cli_path().to_string(),
            home: dialog.get_home().to_string(),
            poll_interval: dialog.get_poll_interval().to_string(),
            auto_start: dialog.get_auto_start(),
            auto_stop: dialog.get_auto_stop(),
        };
        // Closed only once the settings are saved; a refusal or failure shows here.
        match apply_form(form) {
            Ok(settings) => {
                dialog.set_message(SharedString::new());
                let _ = send(Event::SaveSettings {
                    settings,
                    launch_at_login: LaunchAtLogin::from_choices(
                        dialog.get_launch_at_login(),
                        dialog.get_launch_as_admin(),
                    ),
                });
            }
            Err(problem) => dialog.set_message(problem.into()),
        }
    });
    dialog.show()?;
    Ok(dialog)
}

struct SettingsForm {
    cli_path: String,
    home: String,
    poll_interval: String,
    auto_start: bool,
    auto_stop: bool,
}

fn apply_form(form: SettingsForm) -> Result<Settings, String> {
    let poll_interval = form
        .poll_interval
        .parse::<PollInterval>()
        .map_err(|e| e.to_string())?;
    Ok(Settings {
        cli_path: non_empty_path(&form.cli_path),
        home: non_empty_path(&form.home),
        auto_start_daemon: form.auto_start,
        auto_stop_daemon: form.auto_stop,
        poll_interval,
    })
}

fn non_empty_path(text: &str) -> Option<PathBuf> {
    Some(text.trim())
        .filter(|t| !t.is_empty())
        .map(PathBuf::from)
}

fn path_text(path: &Option<PathBuf>) -> SharedString {
    path.as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
        .into()
}

// ---- shared -----------------------------------------------------------------

fn close_on<C: ComponentHandle + 'static>(dialog: &C) -> impl Fn() + 'static {
    let weak = dialog.as_weak();
    move || {
        if let Some(dialog) = weak.upgrade() {
            let _ = dialog.hide();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(poll: &str, cli: &str) -> SettingsForm {
        SettingsForm {
            cli_path: cli.into(),
            home: " ".into(),
            poll_interval: poll.into(),
            auto_start: false,
            auto_stop: true,
        }
    }

    #[test]
    fn field_rows_carry_their_form_index_and_typed_kind() {
        let form = daemon_config::read(&serde_json::json!({ "daemon": { "listen": "h:1" } }));
        let rows: Vec<FieldRow> = form
            .groups()
            .flat_map(|(_, entries)| entries.map(|(id, entry)| field_row(id, entry)))
            .collect();
        assert!(rows.iter().enumerate().all(|(i, row)| row.id == i as i32));
        let row = |label: &str| rows.iter().find(|r| r.label == label).unwrap();
        let listen = row("Bind address");
        assert_eq!(
            (listen.kind, listen.text.as_str()),
            (FieldKind::Text, "h:1")
        );
        let tools = row("Paseo tools for agents");
        assert_eq!((tools.kind, tools.checked), (FieldKind::Checkbox, true));
        let level = row("Console level");
        assert_eq!(
            (level.kind, level.text.as_str()),
            (FieldKind::Choice, "info")
        );
    }

    #[test]
    fn password_validation() {
        assert_eq!(validate_password("", ""), Err("Password cannot be empty"));
        assert_eq!(validate_password("a", "b"), Err("Passwords do not match"));
        assert_eq!(validate_password("a", "a"), Password::new("a".into()));
        let long = "x".repeat(73);
        assert!(validate_password(&long, &long).is_err());
    }

    #[test]
    fn form_maps_blank_paths_to_none_and_validates_interval() {
        let s = apply_form(form(" 7 ", "/opt/paseo")).unwrap();
        assert_eq!(s.cli_path, Some(PathBuf::from("/opt/paseo")));
        assert_eq!(s.home, None);
        assert_eq!(
            (s.poll_interval, s.auto_start_daemon, s.auto_stop_daemon),
            ("7".parse().unwrap(), false, true)
        );
        for bad in ["0", "3601", "abc"] {
            assert_eq!(
                apply_form(form(bad, "")),
                Err(crate::config::InvalidPollInterval.to_string())
            );
        }
    }
}
