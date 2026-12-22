//! The launcher's own settings surface, the activation hotkey it binds, and the
//! residency rules that make a dismiss survivable (spec 21.2).
//!
//! # Why these three live together
//!
//! They are one defect. A launcher that exits on dismiss is only usable while
//! its window is on screen; a launcher that stays resident is only usable while
//! its activation hotkey works; and a hotkey the platform refuses is only
//! recoverable if the user can reach a settings surface and choose another
//! chord. Splitting them across modules would let one be changed without the
//! other two, and the first hand test on Windows found exactly that gap: the
//! process ran, took no hotkey, exited on the first Escape, and left the owner
//! with no window, no shortcut and nowhere to look.
//!
//! # What the host owns
//!
//! `crikey-ui` owns presentation; `crikey-app::launcher_settings` owns the
//! shared declarations, readers and validation. This adapter formats terminal
//! settings and bridges the resident configuration/package authorities. The
//! composition root retains asynchronous OS shortcut registration and the
//! existing runtime owners; package leases never create replacement supervisors.

use std::fmt::Write as _;
use std::process::ExitCode;

#[cfg(test)]
use crikey_app::launcher_settings::{
    configured_hotkey, configured_rounded_corners, configured_show_hints, validate,
};
use crikey_app::launcher_settings::{rows, validate_edit};
use crikey_config::{ConfigStore, KEY_ACTIVATION_HOTKEY};
#[cfg(test)]
use crikey_config::{KEY_MAX_RESULTS, KEY_ROUNDED_CORNERS, KEY_SHOW_HINTS};
use crikey_ui::{LauncherViewModel, UiEffect};

pub(crate) fn apply_navigation_preferences(
    store: Option<&ConfigStore>,
    model: &mut LauncherViewModel,
    history: &mut crikey_app::QueryHistoryStore,
) {
    model.set_resume_delay(crikey_app::launcher_settings::configured_resume_delay(store));
    // A failed startup load is not an authoritative opt-out. Keep the
    // provisional session private without reconciling (or deleting) saved data.
    let Some(store) = store else {
        return;
    };
    let mode = match store.get("launcher.query-history") {
        Some("off") => crikey_app::QueryHistoryMode::Off,
        Some("persistent") => crikey_app::QueryHistoryMode::Persistent,
        None | Some("session") => crikey_app::QueryHistoryMode::Session,
        Some(_) => {
            let message =
                "Query history preference failed: launcher.query-history must be off, session, or persistent";
            eprintln!("crikey: {message}");
            model.set_navigation_notice(message.to_owned());
            return;
        }
    };
    if mode == crikey_app::QueryHistoryMode::Off {
        model.set_query_recall(Vec::new());
    }
    if let Err(error) = history.set_mode(mode) {
        let message = format!("Query history preference failed: {error}");
        eprintln!("crikey: {message}");
        model.set_navigation_notice(message);
    }
}

/// What the source column says for a key no layer supplies.
///
/// `launcher.max-results` and `launcher.profile` have no built-in default, so
/// an unconfigured launcher genuinely has no value for them and must say so
/// rather than show an empty cell that reads as an empty string.
const UNSET: &str = "unset";

/// Writes one accepted setting through the user-global layer and persists it.
///
/// The same layer and the same file `crikey config` reports, so a value changed
/// in the panel is a value the command line agrees about. The returned sentence
/// is what the user is shown: it names the layer that actually wins, because
/// the user-global layer is not the top of the stack — a selected profile or a
/// `crikey run --set` override outranks it, and a panel that reported its own
/// write as effective would be lying about which chord the launcher answers to.
pub(crate) fn persist(store: &mut ConfigStore, key: &str, value: &str) -> Result<String, String> {
    let receipts = validate_edit(store, key, value)?;
    persist_typed(store, key, value, &receipts).map_err(|error| match error {
        crikey_config::ConfigError::Conflict => "Configuration changed; reload and retry this edit".into(),
        crikey_config::ConfigError::PersistedReload => {
            "Setting was saved, but the effective configuration could not be reloaded".into()
        }
        _ => format!("`{key}` could not be written"),
    })
}

/// The worker validates first and retains typed persistence/reload outcomes.
pub(crate) fn persist_typed(
    store: &mut ConfigStore,
    key: &str,
    value: &str,
    validated_sources: &[crikey_config::ConfigRevision],
) -> Result<String, crikey_config::ConfigError> {
    let expected = store.revision();
    store.commit_user_global_checked(key, value, &expected, validated_sources)?;
    let effective = store.get(key).unwrap_or_default();
    if effective == value {
        Ok(format!("{key} = {value}"))
    } else {
        let layer = store.layer_of(key).map_or(UNSET, |layer| layer.as_str());
        Ok(format!(
            "{key} saved as {value}, but {layer} still supplies {effective}"
        ))
    }
}

/// Arms the launcher to come up with the settings panel open on the hotkey row,
/// and returns the diagnostic the caller must also record.
///
/// A resident launcher with no working hotkey is the trap the first Windows
/// test fell into: the process is alive, nothing raises it, and nothing on
/// screen says so. Opening the panel on the row that has to change is the only
/// report the user can act on — the stderr line is discarded for a
/// GUI-subsystem process, and the startup log is only found by someone who
/// already suspects the problem.
pub(crate) fn surface_hotkey_failure(
    view_model: &mut LauncherViewModel,
    accelerator: &str,
    reason: &str,
) -> String {
    view_model.open_settings(Some(KEY_ACTIVATION_HOTKEY));
    format!(
        "crikey: the activation hotkey {accelerator} could not be registered: {reason}; CriKey \
         stays running and has opened its settings so another chord can be chosen"
    )
}

// ---------------------------------------------------------------------------
// Residency
// ---------------------------------------------------------------------------

/// What one UI effect does to the window and to the process.
///
/// Only a deliberate quit ends the process. Before this existed the dismiss and
/// execute paths exited whenever the activation hotkey had failed to register,
/// which turned a shortcut conflict on the user's desktop into a launcher that
/// disappeared on the first Escape and could only be started again from a
/// terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Residency {
    /// Hide the window; the process keeps waiting for an activation.
    Hide,
    /// Tear the launcher down: stop the workers, release the launcher lock and
    /// leave.
    Exit,
}

/// The residency consequence of `effect`, or `None` when it has none.
///
/// Deliberately not a function of whether the activation hotkey is live. That
/// input is what produced the defect: it made the launcher's lifetime depend on
/// a condition the user could not see, so one Escape keystroke either hid the
/// window or ended the session depending on what else happened to be running on
/// their desktop.
pub(crate) fn residency(effect: &UiEffect) -> Option<Residency> {
    match effect {
        UiEffect::Dismissed => Some(Residency::Hide),
        UiEffect::Quit => Some(Residency::Exit),
        // A page keeps the launcher exactly where it is. Closing one returns
        // the user to their results, which is a change of surface and not a
        // reason to hide the window or end the process.
        UiEffect::Query(_)
        | UiEffect::RecallQuery
        | UiEffect::ClearQueryHistory
        | UiEffect::InputBatch { .. }
        | UiEffect::Execute { .. }
        | UiEffect::ExecuteStandard { .. }
        | UiEffect::RefreshStandard(_)
        | UiEffect::OpenStandardLink { .. }
        | UiEffect::InvokeCommand { .. }
        | UiEffect::MutateCommandPreferences { .. }
        | UiEffect::ResetCommandRanking { .. }
        | UiEffect::OpenPreviewLink { .. }
        | UiEffect::SetSetting { .. }
        | UiEffect::ManageSettings(_)
        | UiEffect::PageInput(_)
        | UiEffect::WebInput(_)
        | UiEffect::WebIme(_)
        | UiEffect::ResizePage { .. }
        | UiEffect::ClosePage => None,
        UiEffect::ExecuteActionless { .. } => None,
    }
}

// ---------------------------------------------------------------------------
// `crikey settings`
// ---------------------------------------------------------------------------

/// A completed operation that found nothing wrong.
const EX_OK: u8 = 0;
/// A completed operation that could not read the configuration.
const EX_INVALID: u8 = 1;
/// An argument list this module could not parse.
const EX_USAGE: u8 = 64;

pub(crate) const SETTINGS_USAGE: &str = "\
crikey settings - report and change the launcher's own settings

USAGE:
    crikey settings
    crikey settings set <KEY> <VALUE>
    crikey settings --help

Reports every setting the launcher's settings panel offers: its key, the label
the panel shows, the layer that supplied the winning value, and that value. A
setting no layer supplies is reported with layer=unset.

`set` writes through the same user-global layer the panel writes, so a value
changed here and a value changed in the panel are the same value. A running
launcher picks the change up on its next configuration reload. If a higher
layer - a selected profile, or a `crikey run --set` override - still supplies
a different value, that is said rather than hidden.
";

/// `crikey settings` — the panel's rows, on a terminal.
///
/// The same rows and the same effective values the panel shows, in the
/// whitespace-separated `key=value` shape every other CriKey command prints, so
/// the settings surface is reachable on a machine where the graphical one is
/// exactly what is broken.
pub(crate) fn run(args: &[String]) -> ExitCode {
    match args.first().map(String::as_str) {
        None => {}
        Some("-h" | "--help") if args.len() == 1 => {
            print!("{SETTINGS_USAGE}");
            return ExitCode::from(EX_OK);
        }
        Some("set") => return set(&args[1..]),
        Some(other) => {
            eprintln!("crikey: `settings` takes no arguments, got `{other}`\n\n{SETTINGS_USAGE}");
            return ExitCode::from(EX_USAGE);
        }
    }
    let store = match crate::config_commands::load() {
        Ok(store) => store,
        Err(message) => {
            eprintln!("crikey: {message}");
            return ExitCode::from(EX_INVALID);
        }
    };
    for row in rows(Some(&store)) {
        println!(
            "key={} label={} layer={} value={}",
            encode(&row.key),
            encode(&row.label),
            encode(&row.source),
            encode(&row.value)
        );
    }
    ExitCode::from(EX_OK)
}

/// `crikey settings set <KEY> <VALUE>` — the panel's edit, on a terminal.
///
/// It refuses an unknown key rather than writing it, because a launcher setting
/// nothing reads is indistinguishable from a typo, and a typo silently accepted
/// here is a hotkey the user believes they changed.
fn set(args: &[String]) -> ExitCode {
    let [key, value] = args else {
        eprintln!("crikey: `settings set` takes exactly a key and a value\n\n{SETTINGS_USAGE}");
        return ExitCode::from(EX_USAGE);
    };
    let mut store = match crate::config_commands::load() {
        Ok(store) => store,
        Err(message) => {
            eprintln!("crikey: {message}");
            return ExitCode::from(EX_INVALID);
        }
    };
    match persist(&mut store, key, value) {
        Ok(message) => {
            println!("{message}");
            ExitCode::from(EX_OK)
        }
        Err(message) => {
            eprintln!("crikey: {message}");
            ExitCode::from(EX_INVALID)
        }
    }
}

/// Mirrors `config_commands::encode` exactly (spec §28 output contract).
fn encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

pub(crate) fn closed_runtime_effect(effect: &UiEffect, owners: &[crikey_core::PluginId]) -> bool {
    match effect {
        // The dispatch loop checks each inner effect separately.
        UiEffect::InputBatch { .. } => false,
        UiEffect::ExecuteStandard { owner, .. }
        | UiEffect::OpenStandardLink { owner, .. }
        | UiEffect::ExecuteActionless { owner, .. }
        | UiEffect::Execute { owner, .. } => owners.contains(owner),
        UiEffect::InvokeCommand { reference, .. } => owners.contains(&reference.provider_id),
        UiEffect::OpenPreviewLink { target, .. } => owners.contains(&target.plugin),
        UiEffect::RefreshStandard(_)
        | UiEffect::PageInput(_)
        | UiEffect::WebInput(_)
        | UiEffect::WebIme(_)
        | UiEffect::ResizePage { .. } => true,
        UiEffect::Query(_)
        | UiEffect::RecallQuery
        | UiEffect::ClearQueryHistory
        | UiEffect::Dismissed
        | UiEffect::ManageSettings(_)
        | UiEffect::SetSetting { .. }
        | UiEffect::MutateCommandPreferences { .. }
        | UiEffect::ResetCommandRanking { .. }
        | UiEffect::ClosePage
        | UiEffect::Quit => false,
    }
}

/// Process-scoped consumer state; closing a logical view never owns/cancels a job.
pub(crate) struct Management {
    pub panel: crikey_ui::settings_management::Panel,
    ids: std::collections::BTreeMap<u64, crikey_app::package_jobs::JobId>,
    jobs: std::collections::BTreeMap<u64, crikey_ui::settings_management::Job>,
    edit: Option<(String, u64)>,
    query: String,
    pending_search: Option<super::command_preferences::SettingsOperation>,
    plugin: Option<crikey_core::PluginId>,
    refresh_pending: bool,
    focus: Option<(crikey_ui::ViewId, Option<String>)>,
    pending_category: Option<crikey_ui::settings_management::Category>,
    package_unavailable: bool,
}
impl Management {
    pub fn new() -> Self {
        Self {
            panel: Default::default(),
            ids: Default::default(),
            jobs: Default::default(),
            edit: None,
            pending_search: None,
            query: String::new(),
            plugin: None,
            refresh_pending: false,
            focus: None,
            pending_category: None,
            package_unavailable: false,
        }
    }
    pub(crate) fn package_worker(
        &mut self,
        result: Result<crikey_app::package_jobs::PackageJobs, std::io::Error>,
    ) -> Option<crikey_app::package_jobs::PackageJobs> {
        result.map_err(|_| {
            let message = "Package management unavailable: configured roots exceed worker bounds or the worker could not start";
            eprintln!("crikey: {message}");
            self.package_unavailable = true;
            self.panel.notice = message.into();
        }).ok()
    }
    pub(crate) fn observe_runtime_state(&mut self, state: PluginAdmission) {
        use crikey_ui::settings_management::RuntimeState;
        self.panel.runtime_state = match state {
            PluginAdmission::Open => RuntimeState::Open,
            PluginAdmission::Closing { .. } => RuntimeState::Closing,
            PluginAdmission::Offline { .. } => RuntimeState::Offline,
            PluginAdmission::FailedClosed { .. } => RuntimeState::FailedClosed,
        };
    }
    pub(crate) fn configuration_loaded(
        &mut self,
        revision_changed: bool,
        authoritative: bool,
        current: Option<(crikey_ui::ViewId, crikey_ui::ViewKind)>,
        worker: &super::command_preferences::PreferenceWorker,
    ) {
        if revision_changed || authoritative && !self.panel.authoritative {
            if let Some((view, crikey_ui::ViewKind::Settings)) = current {
                self.refresh(view, worker);
            }
        }
    }
    pub(crate) fn observe_configuration_authority(
        &mut self,
        state: super::command_preferences::CompletionState,
    ) -> bool {
        use super::command_preferences::CompletionState;
        let authoritative = state == CompletionState::Authoritative;
        if !authoritative {
            self.configuration_unavailable(state == CompletionState::SchemaUnavailable);
        }
        authoritative
    }
    pub fn configuration_unavailable(&mut self, schema_rejected: bool) {
        self.panel.notice =
            "Configuration authority unavailable; displayed values are last known, edits are not authorized"
                .into();
        self.panel.authoritative = false;
        if schema_rejected && !self.panel.schema_rejected {
            self.panel.schema_refusal = crikey_ui::next_setting_edit_id();
            self.panel.schema_rejected = true;
        }
    }
    pub fn search(
        &mut self,
        view: crikey_ui::ViewId,
        operation: super::command_preferences::SettingsOperation,
        worker: &super::command_preferences::PreferenceWorker,
        expected: Option<(u64, u64)>,
    ) {
        // Metadata is replace-latest, but a persistence receipt is not. Keep
        // the accepted edit's correlation until its terminal response arrives.
        if self.panel.view != Some(view) {
            self.edit = None;
            self.pending_search = None;
        }
        match &operation {
            super::command_preferences::SettingsOperation::Search { text } => {
                self.query.clone_from(text);
                self.plugin = None;
                if self.edit.is_some() {
                    self.pending_search = Some(operation);
                    return;
                }
            }
            super::command_preferences::SettingsOperation::BrowsePlugin { plugin } => {
                self.plugin = Some(plugin.clone());
                if self.edit.is_some() {
                    self.pending_search = Some(operation);
                    return;
                }
            }
            super::command_preferences::SettingsOperation::Edit { .. } => (),
        }
        self.panel.view = Some(view);
        self.panel.request = crikey_ui::next_setting_edit_id();
        let (config, schema) = expected.unwrap_or((self.panel.config, 0));
        self.panel.loading = true;
        if worker
            .submit_settings(super::command_preferences::SettingsRequest {
                view,
                request_id: self.panel.request,
                expected_config: config,
                expected_schema: schema,
                operation,
            })
            .is_err()
        {
            self.edit = None;
            self.panel.loading = false;
            self.panel.notice = "Configuration authority is busy or unavailable; no edit was accepted".into();
        }
    }
    pub fn refresh(
        &mut self,
        view: crikey_ui::ViewId,
        worker: &super::command_preferences::PreferenceWorker,
    ) {
        if self.panel.loading {
            self.refresh_pending = true;
            return;
        }
        let operation = self.plugin.clone().map_or_else(
            || super::command_preferences::SettingsOperation::Search {
                text: self.query.clone(),
            },
            |plugin| super::command_preferences::SettingsOperation::BrowsePlugin { plugin },
        );
        self.search(view, operation, worker, None);
    }
    fn select_category(
        &mut self,
        view: crikey_ui::ViewId,
        category: crikey_ui::settings_management::Category,
        worker: &super::command_preferences::PreferenceWorker,
    ) {
        self.panel.category = category;
        self.pending_category = None;
        self.search(
            view,
            super::command_preferences::SettingsOperation::Search { text: String::new() },
            worker,
            None,
        );
        self.panel.query_reset = crikey_ui::next_setting_edit_id();
    }
    pub fn route_focus(
        &mut self,
        view: crikey_ui::ViewId,
        focus: Option<&str>,
        worker: &super::command_preferences::PreferenceWorker,
    ) -> bool {
        use crikey_ui::settings_management::Category;
        if self
            .focus
            .as_ref()
            .is_some_and(|(old_view, old_focus)| *old_view == view && old_focus.as_deref() == focus)
        {
            return false;
        }
        self.focus = Some((view, focus.map(str::to_owned)));
        let category = focus.and_then(|focus| {
            let focus = focus.strip_prefix("record:").unwrap_or(focus);
            crikey_app::launcher_settings::declaration(focus)
                .and_then(|declaration| Category::from_metadata(declaration.category))
                .or_else(|| focus.starts_with("command:").then_some(Category::Shortcuts))
        });
        let Some(category) = category else {
            return false;
        };
        self.pending_category = Some(category);
        // Keep the existing bootstrap recovery rows visible until real metadata
        // arrives; no UI-owned key/category table authorizes fallback fields.
        if self.panel.schema != 0 || category == Category::Shortcuts {
            self.panel.category = category;
        }
        self.search(
            view,
            super::command_preferences::SettingsOperation::Search { text: String::new() },
            worker,
            None,
        );
        self.panel.query_reset = crikey_ui::next_setting_edit_id();
        true
    }
    fn current_package_target(&self, request: &crikey_ui::settings_management::Request) -> bool {
        use crikey_ui::settings_management::Request;
        match request {
            Request::Remove { kind, id } => self
                .panel
                .packages
                .iter()
                .any(|row| row.installed && row.kind == Some(*kind) && &row.id == id),
            Request::Enable { plugin, .. } => self
                .panel
                .packages
                .iter()
                .any(|row| row.enabled.is_some() && row.plugin.as_ref() == Some(plugin)),
            Request::Install(id) => self
                .panel
                .packages
                .iter()
                .any(|row| !row.installed && row.plugin.is_none() && &row.id == id),
            Request::Details(target) => self.panel.packages.iter().any(|row| match target {
                crikey_ui::settings_management::PackageDetailsTarget::Index { id } => {
                    row.plugin.is_none() && &row.id == id
                }
                crikey_ui::settings_management::PackageDetailsTarget::Local { kind, id } => {
                    row.plugin.is_some() && row.kind == Some(*kind) && &row.id == id
                }
            }),
            Request::Search(_)
            | Request::Category(_)
            | Request::BrowsePlugin(_)
            | Request::LegacyConfiguration(_)
            | Request::Edit { .. }
            | Request::Packages
            | Request::PackageSearch(_)
            | Request::UpdateIndex
            | Request::InstallFrom { .. }
            | Request::Diagnose(_)
            | Request::Cancel(_) => true,
        }
    }
    pub fn request(
        &mut self,
        request: crikey_ui::settings_management::Request,
        view: crikey_ui::ViewId,
        worker: &super::command_preferences::PreferenceWorker,
        packages: Option<&crikey_app::package_jobs::PackageJobs>,
    ) {
        use super::command_preferences::{SettingsOperation as S, SettingsTarget};
        use crikey_app::package_jobs::{PackageOperation as P, PackageShowTarget};
        use crikey_ui::settings_management::{PackageDetailsTarget, Request as R};
        if !self.current_package_target(&request) {
            self.panel.notice = "Package inventory changed; refresh and select the operation again".into();
            return;
        }
        if self.panel.view != Some(view) {
            self.edit = None;
            self.pending_search = None;
        }
        let operation = match request {
            R::Category(category) => {
                self.select_category(view, category, worker);
                return;
            }
            R::Search(text) => {
                self.pending_category = None;
                self.search(view, S::Search { text }, worker, None);
                return;
            }
            R::BrowsePlugin(plugin) => {
                self.pending_category = None;
                self.panel.category = crikey_ui::settings_management::Category::Plugins;
                self.search(view, S::BrowsePlugin { plugin }, worker, None);
                return;
            }
            R::LegacyConfiguration(id) => {
                self.panel.edit_notice = format!(
                    "Legacy configuration for {id}: settings are read from {id}.ini, or the declared main module's .ini, inside the active package directory. Legacy code can also manage files in the launcher user-configuration directory. These files retain their legacy syntax; schema-based plugin TOML edits do not rewrite them. Follow this package's configuration instructions."
                ).into();
                return;
            }
            R::Edit {
                request_id,
                key,
                plugin,
                draft,
                config,
                schema,
            } => {
                if self.edit.is_some() {
                    self.panel.edit_notice = "An edit is still awaiting its saved-state receipt".into();
                    return;
                }
                self.panel.view = Some(view);
                self.edit = Some((key.clone(), request_id));
                self.search(
                    view,
                    S::Edit {
                        key,
                        target: plugin.map_or(SettingsTarget::UserGlobal, |plugin| {
                            SettingsTarget::PluginUser { plugin }
                        }),
                        draft,
                    },
                    worker,
                    Some((config, schema)),
                );
                return;
            }
            R::Packages => P::List,
            R::PackageSearch(text) => P::Search(text),
            R::Details(target) => P::Show(match target {
                PackageDetailsTarget::Index { id } => PackageShowTarget::Index { id },
                PackageDetailsTarget::Local { kind, id } => PackageShowTarget::Local { kind, id },
            }),
            R::UpdateIndex => P::UpdateIndex,
            R::Install(id) => P::InstallIndexed(id),
            R::InstallFrom { source, kind } => {
                use crikey_package_manager::InstallSource;
                use crikey_ui::settings_management::SourceKind;
                match kind {
                    SourceKind::Index => P::InstallIndexed(source),
                    SourceKind::Directory => P::Install(InstallSource::Directory(source.into())),
                    SourceKind::Archive => P::Install(InstallSource::Archive(source.into())),
                    SourceKind::Legacy => P::Install(InstallSource::LegacyPackage(source.into())),
                    SourceKind::Url => P::Install(InstallSource::Url(source)),
                }
            }
            R::Remove { kind, id } => P::Remove { kind, id },
            R::Enable { plugin, enabled } => {
                if enabled {
                    P::Enable(plugin.0)
                } else {
                    P::Disable(plugin.0)
                }
            }
            R::Diagnose(id) => P::Doctor(id),
            R::Cancel(id) => {
                use crikey_app::package_jobs::CancellationStatus;
                self.panel.notice = match self
                    .ids
                    .get(&id)
                    .and_then(|id| packages.map(|packages| packages.cancel(*id)))
                {
                    Some(CancellationStatus::Requested) => {
                        "Cancellation requested; waiting for the actual terminal result"
                    }
                    Some(CancellationStatus::NotCancellable) => {
                        "Not cancellable during commit/reconciliation; the job is still running"
                    }
                    Some(CancellationStatus::AlreadyTerminal) => "Job already finished",
                    _ => "Job is no longer retained",
                }
                .into();
                return;
            }
        };
        let Some(packages) = packages else {
            self.panel.notice = "Package management unavailable; launcher settings remain available".into();
            return;
        };
        self.make_package_history_room(packages);
        match packages.submit(operation) {
            Ok(id) => {
                self.ids.insert(crikey_ui::next_setting_edit_id(), id);
                self.panel.notice = "Background job accepted; closing Settings does not cancel it".into();
            }
            Err(_) => {
                self.panel.notice = "Package job refused: input, capacity or ownership unavailable".into()
            }
        }
    }
    fn make_package_history_room(&mut self, packages: &crikey_app::package_jobs::PackageJobs) {
        // Both explicit requests and mutation-triggered inventory use the same
        // bounded policy; never evict a running or undelivered terminal job.
        if self.ids.len() >= 128 {
            if let Some(id) = self.jobs.iter().find(|(_, job)| job.terminal).map(|(id, _)| *id) {
                if self.ids.get(&id).is_some_and(|job| packages.forget(*job)) {
                    self.ids.remove(&id);
                    self.jobs.remove(&id);
                }
            }
        }
    }
    pub fn drain(
        &mut self,
        current: Option<(crikey_ui::ViewId, crikey_ui::ViewKind)>,
        worker: &super::command_preferences::PreferenceWorker,
        packages: Option<&crikey_app::package_jobs::PackageJobs>,
    ) {
        use super::command_preferences::{SettingsFailure, SettingsPayload};
        if self.panel.view.is_some()
            && current != self.panel.view.map(|view| (view, crikey_ui::ViewKind::Settings))
        {
            // Persistence remains worker-owned, but a closed view no longer
            // owns a draft or any metadata deferred on that draft's receipt.
            self.edit = None;
            self.pending_search = None;
            self.panel.loading = false;
            self.refresh_pending = false;
        }
        while let Some(response) = worker.take_settings() {
            if current != Some((response.view, crikey_ui::ViewKind::Settings))
                || self.panel.view != Some(response.view)
                || self.panel.request != response.request_id
            {
                continue;
            }
            self.panel.loading = false;
            self.panel.config = response.config_revision;
            self.panel.schema = response.schema_revision;
            match response.result {
                Ok(SettingsPayload::Search { results, mut rows }) => {
                    self.panel.projection_config = response.config_revision;
                    self.panel.projection_schema = response.schema_revision;
                    self.panel.authoritative = true;
                    self.panel.schema_rejected = false;
                    if let Some(category) = self.pending_category.take() {
                        self.panel.category = category;
                    }
                    self.panel.fields = results
                        .hits
                        .into_iter()
                        .filter_map(|hit| {
                            let index = rows.iter().position(|row| row.key == hit.key)?;
                            let row = rows.swap_remove(index);
                            let declaration = crikey_app::launcher_settings::declaration(&hit.key);
                            let max_bytes = declaration.map_or(4096, |setting| setting.max_edit_bytes());
                            let control = if row.secret || !row.value_available {
                                crikey_ui::SettingControl::Text
                            } else {
                                match declaration.map(|setting| setting.control) {
                                    Some(crikey_app::launcher_settings::Control::Choice { options }) => {
                                        crikey_ui::SettingControl::Choice { options }
                                    }
                                    // An optional plugin boolean without a value stays
                                    // unset and uses the text editor until saved.
                                    _ if matches!(hit.control.as_str(), "boolean" | "bool")
                                        && (hit.key.starts_with("launcher.")
                                            || matches!(row.value.as_str(), "true" | "false")) =>
                                    {
                                        crikey_ui::SettingControl::Toggle {
                                            on: row.value != "false",
                                        }
                                    }
                                    _ => crikey_ui::SettingControl::Text,
                                }
                            };
                            Some(crikey_ui::settings_management::Field {
                                plugin: (!hit.key.starts_with("launcher."))
                                    .then_some(crikey_core::PluginId(hit.navigation_target)),
                                key: hit.key,
                                label: hit.label,
                                description: hit.description,
                                category: hit.category,
                                value: row.value,
                                source: row.source,
                                restart: row.requires_restart,
                                secret: row.secret,
                                control,
                                max_bytes,
                                value_available: row.value_available,
                            })
                        })
                        .collect::<Vec<_>>()
                        .into();
                    self.panel.notice = if self.package_unavailable {
                        "Package management unavailable; launcher settings remain available"
                    } else if results.truncated {
                        "Results truncated; narrow the search"
                    } else {
                        ""
                    }
                    .into();
                }
                Ok(SettingsPayload::Saved { row }) => {
                    let shadowed = row.source
                        != if row.key.starts_with("launcher.") {
                            "user-global"
                        } else {
                            "user-plugin"
                        };
                    self.panel.edit_notice = format!(
                        "Saved. {}Effective source: {}. {}",
                        if shadowed {
                            "The user setting is shadowed. "
                        } else {
                            ""
                        },
                        row.source,
                        if row.requires_restart {
                            "Next launch required."
                        } else {
                            "Live delivery is asynchronous; active shortcut binding is shown separately."
                        },
                    )
                    .into();
                    self.panel.acknowledged = self.edit.take();
                    let mut fields = self.panel.fields.to_vec();
                    if let Some(field) = fields.iter_mut().find(|field| field.key == row.key) {
                        field.value_available = row.value_available;
                        if matches!(field.control, crikey_ui::SettingControl::Toggle { .. }) {
                            field.control = if row.value_available {
                                crikey_ui::SettingControl::Toggle {
                                    on: row.value != "false",
                                }
                            } else {
                                crikey_ui::SettingControl::Text
                            };
                        }
                        field.value = row.value;
                        field.source = row.source;
                    }
                    self.panel.fields = fields.into();
                    self.refresh_pending = true;
                }
                Err(failure) => {
                    self.edit = None;
                    if matches!(
                        failure,
                        SettingsFailure::Unsupported | SettingsFailure::Projection
                    ) {
                        // A successful reload can refuse metadata without losing
                        // authority. Publish no fields, not another owner's or
                        // a retired schema's last public/private projection.
                        self.panel.authoritative = true;
                        self.panel.schema_rejected = false;
                        self.panel.fields = Default::default();
                        self.panel.projection_config = response.config_revision;
                        self.panel.projection_schema = response.schema_revision;
                    }
                    if failure == SettingsFailure::StaleSchema {
                        // The typed refusal itself revokes private editor state,
                        // even when a failed reload retains the last schema revision.
                        self.panel.schema_refusal = response.request_id;
                        self.panel.schema_rejected = true;
                    }
                    if matches!(
                        failure,
                        SettingsFailure::Unavailable
                            | SettingsFailure::PersistedReload
                            | SettingsFailure::StaleSchema
                    ) {
                        self.panel.authoritative = false;
                    }
                    self.panel.edit_notice = match failure {
                        SettingsFailure::Conflict => "Configuration changed. Draft retained; refresh settings and explicitly rebase before saving",
                        SettingsFailure::StaleSchema => "Setting declaration changed. Secret drafts were cleared; refresh before editing. Nonsecret drafts are retained",
                        SettingsFailure::Unavailable => "Configuration authority unavailable; no edit accepted",
                        SettingsFailure::Unsupported => "This package has no supported settings declaration",
                        SettingsFailure::Projection => "Settings metadata exceeds display limits; configuration authority remains available",
                        SettingsFailure::Invalid => "Edit rejected by the setting declaration; draft retained",
                        SettingsFailure::Write => "Setting could not be written to disk; draft retained",
                        SettingsFailure::PersistedReload => "Setting was saved, but effective reload failed. Do not assume the old value remains on disk",
                    }.into();
                }
            }
        }
        if !self.panel.loading {
            if let Some(operation) = self.pending_search.take() {
                self.refresh_pending = false;
                if let Some((view, crikey_ui::ViewKind::Settings)) = current {
                    self.search(view, operation, worker, None);
                }
            }
        }
        if self.refresh_pending && !self.panel.loading {
            self.refresh_pending = false;
            if let Some((view, crikey_ui::ViewKind::Settings)) = current {
                self.refresh(view, worker);
            }
        }
        let Some(packages) = packages else {
            return;
        };
        let mut jobs_changed = false;
        let mut refresh_inventory = false;
        for snapshot in packages.drain_events(128) {
            let Some(id) = self
                .ids
                .iter()
                .find(|(_, backend)| **backend == snapshot.id)
                .map(|(id, _)| *id)
            else {
                continue;
            };
            if self
                .jobs
                .get(&id)
                .is_some_and(|old| old.sequence >= snapshot.sequence)
            {
                continue;
            }
            jobs_changed = true;
            if snapshot.outcome.is_some()
                && matches!(snapshot.operation, "install" | "remove" | "enable" | "disable")
            {
                refresh_inventory = true;
            }
            if let Some(outcome) = snapshot.outcome.as_ref() {
                self.observe_package_outcome(outcome);
            }
            let status = self.package_job_status(
                snapshot.operation,
                snapshot.outcome.as_ref(),
                snapshot.phase,
                snapshot.measured_progress,
            );
            self.jobs.insert(
                id,
                crikey_ui::settings_management::Job {
                    id,
                    sequence: snapshot.sequence,
                    operation: snapshot.operation,
                    terminal: snapshot.outcome.is_some(),
                    status,
                },
            );
        }
        if refresh_inventory {
            self.make_package_history_room(packages);
            if let Ok(id) = packages.submit(crikey_app::package_jobs::PackageOperation::List) {
                self.ids.insert(crikey_ui::next_setting_edit_id(), id);
            }
        }
        if jobs_changed {
            self.panel.jobs = self.jobs.values().cloned().collect::<Vec<_>>().into();
        }
    }

    fn package_job_status(
        &mut self,
        operation: &str,
        outcome: Option<&crikey_app::package_jobs::JobOutcome>,
        phase: crikey_app::package_jobs::JobPhase,
        progress: Option<(u64, u64)>,
    ) -> Arc<str> {
        use crikey_app::package_jobs::{JobOutcome, JobPhase};
        match outcome {
            Some(JobOutcome::Completed {
                report,
                restart_required,
                details_truncated,
                ..
            }) => {
                if *details_truncated {
                    self.panel.notice = "Job details truncated by the reporting limit".into();
                }
                if *restart_required {
                    self.panel.notice = if matches!(operation, "install" | "remove") {
                        if self.panel.runtime_state == crikey_ui::settings_management::RuntimeState::Offline {
                            "Operation finished. Third-party runtimes remain closed until next launch"
                        } else {
                            "Operation finished. Package changes require the next launch"
                        }
                    } else {
                        "Configuration saved. The runtime change requires the next launch"
                    }
                    .into();
                }
                report.clone()
            }
            Some(JobOutcome::Failed {
                error,
                reconciliation,
                ..
            }) => {
                // Restart policy is not evidence of a successful configuration write.
                self.panel.notice = if reconciliation.is_some() {
                    "Reconciliation failed; plugin admission remains failed-closed"
                } else if matches!(operation, "install" | "remove")
                    && self.panel.runtime_state == crikey_ui::settings_management::RuntimeState::Offline
                {
                    "Package operation failed; third-party runtimes remain closed until next launch"
                } else if self.panel.runtime_state == crikey_ui::settings_management::RuntimeState::FailedClosed {
                    "Package operation failed; third-party runtime admission remains failed-closed"
                } else if self.panel.runtime_state == crikey_ui::settings_management::RuntimeState::Closing {
                    "Package operation failed; third-party runtime shutdown/reconciliation is still in progress"
                } else if error.code == "configuration-persisted-reload" {
                    "Configuration was persisted but effective reload failed; next launch required"
                } else {
                    "Operation failed; see job details"
                }
                .into();
                match reconciliation {
                    Some(reconciliation) => {
                        format!("{}\nReconciliation: {}", error.detail, reconciliation.detail).into()
                    }
                    None => error.detail.clone(),
                }
            }
            Some(JobOutcome::Cancelled) => "Cancelled".into(),
            None => match progress {
                Some((done, total)) => format!("{phase:?}: {done}/{total}").into(),
                None => match phase {
                    JobPhase::Queued => "Queued",
                    JobPhase::Working => "Working (indeterminate)",
                    JobPhase::Commit => "Committing — not cancellable",
                    JobPhase::Reconciling => "Reconciling actual disk/configuration state",
                    JobPhase::Terminal => "Terminal",
                }
                .into(),
            },
        }
    }
    fn observe_package_outcome(&mut self, outcome: &crikey_app::package_jobs::JobOutcome) {
        if let crikey_app::package_jobs::JobOutcome::Completed { rows: Some(rows), .. } = outcome {
            self.panel.packages = rows
                .iter()
                .map(|row| crikey_ui::settings_management::Package {
                    id: row.package_id.clone(),
                    plugin: row.plugin.clone(),
                    kind: row.kind,
                    name: row.name.clone(),
                    version: row.version.clone(),
                    summary: row.summary.clone(),
                    installed: row.installed,
                    enabled: row.enabled,
                })
                .collect::<Vec<_>>()
                .into();
            self.panel.packages_revision = self
                .panel
                .packages_revision
                .checked_add(1)
                .expect("package presentation revision exhausted");
        }
    }
}

use crikey_app::package_jobs::{JobError, PackageOwner, QuiescentPlugins};
use crikey_app::runtime_control::{
    AdmissionGate, DriverControl, PluginAdmission, StopTicket, StoppedRuntime,
};
use std::num::NonZeroU64;
use std::sync::{mpsc, Arc, Mutex};

pub(crate) enum WebSettlement {
    #[cfg(target_os = "linux")]
    Owned(super::web_host::WebStopTicket),
    /// Minted only by the composition owner inspecting its actual absent owner.
    NoOwner,
    Failed,
}
#[derive(Clone)]
struct ExpectedRuntime {
    runtime: &'static str,
    owners: Arc<std::collections::BTreeSet<crikey_core::PluginId>>,
    declared: usize,
}
impl ExpectedRuntime {
    fn capture(control: &DriverControl) -> Self {
        Self {
            runtime: control.runtime(),
            owners: Arc::new(control.startup_owners().iter().cloned().collect()),
            declared: control.startup_owners().len(),
        }
    }
    fn matches(&self, proof: &StoppedRuntime, epoch: NonZeroU64) -> bool {
        if proof.runtime() != self.runtime
            || proof.epoch() != epoch
            || self.owners.len() != self.declared
            || proof.owners().len() != self.declared
        {
            return false;
        }
        let stopped: std::collections::BTreeSet<_> = proof.owners().iter().collect();
        stopped.len() == self.declared && self.owners.iter().eq(stopped)
    }
}

pub(crate) fn retire_package_commands(
    search: &mut crikey_app::SearchService,
    configuration: &super::command_preferences::PreferenceWorker,
    hotkeys: &crikey_app::CommandHotkeys,
    owners: &[crikey_core::PluginId],
) -> Result<(), crikey_app::RegistryError> {
    configuration.retire_runtime_packages();
    hotkeys.revoke_owners(owners);
    search.revoke_runtime_owners(owners)
}

pub(crate) fn spawn_package_shutdown(
    jobs: Option<crikey_app::package_jobs::PackageJobs>,
    bundle: StopBundle,
    lock: Arc<crikey_package_manager::LauncherLock>,
    done: mpsc::SyncSender<Result<(), ()>>,
    wake: impl FnOnce() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let result = settle_package_shutdown(jobs, bundle);
        drop(lock);
        let _ = done.send(result);
        wake();
    })
}

pub(crate) fn settle_package_shutdown(
    mut jobs: Option<crikey_app::package_jobs::PackageJobs>,
    bundle: StopBundle,
) -> Result<(), ()> {
    let jobs_result = jobs.as_mut().map_or(Ok(()), |jobs| jobs.shutdown());
    let stop_result = bundle.settle();
    drop(jobs);
    if jobs_result.is_ok() && stop_result.is_ok() {
        Ok(())
    } else {
        Err(())
    }
}

pub(crate) struct StopBundle {
    pub epoch: NonZeroU64,
    tickets: Vec<(ExpectedRuntime, StopTicket)>,
    pub web: WebSettlement,
    pub failed: bool,
}
impl StopBundle {
    fn request(
        epoch: NonZeroU64,
        controls: &[DriverControl],
        expected: &[ExpectedRuntime],
        web: Result<WebSettlement, JobError>,
    ) -> Self {
        let mut failed = controls.len() != expected.len();
        let mut tickets = Vec::with_capacity(controls.len());
        for (census, control) in expected.iter().zip(controls) {
            match control.request_stop(epoch) {
                Ok(ticket) => tickets.push((census.clone(), ticket)),
                Err(_) => failed = true,
            }
        }
        let web = web.unwrap_or_else(|_| {
            failed = true;
            WebSettlement::Failed
        });
        Self {
            epoch,
            tickets,
            web,
            failed,
        }
    }
    pub fn settle(self) -> Result<Vec<StoppedRuntime>, JobError> {
        let mut failed = self.failed;
        let mut ledger = Vec::with_capacity(self.tickets.len());
        for (expected, ticket) in self.tickets {
            match ticket.wait() {
                Ok(proof) if expected.matches(&proof, self.epoch) => ledger.push(proof),
                _ => failed = true,
            }
        }
        match self.web {
            #[cfg(target_os = "linux")]
            WebSettlement::Owned(ticket) => match ticket.wait() {
                Ok(proof) if proof.epoch() == self.epoch => (),
                _ => failed = true,
            },
            WebSettlement::NoOwner => (),
            WebSettlement::Failed => failed = true,
        }
        if failed {
            Err(JobError::new(
                "runtime-stop-failed",
                "Runtime physical teardown failed; admission remains closed",
            ))
        } else {
            Ok(ledger)
        }
    }
}
pub(crate) struct BeginQuiescence {
    pub reply: mpsc::SyncSender<Result<StopBundle, JobError>>,
}
pub(crate) struct ResidentOwner {
    pub gate: AdmissionGate,
    sender: mpsc::SyncSender<BeginQuiescence>,
    wake: Arc<dyn Fn() + Send + Sync>,
    controls: Vec<DriverControl>,
    ledger: Arc<Mutex<Option<Vec<StoppedRuntime>>>>,
    expected: Arc<[ExpectedRuntime]>,
}
impl ResidentOwner {
    pub fn new(
        controls: Vec<DriverControl>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> (Arc<Self>, mpsc::Receiver<BeginQuiescence>) {
        let (sender, receiver) = mpsc::sync_channel(1);
        let expected = controls
            .iter()
            .map(ExpectedRuntime::capture)
            .collect::<Vec<_>>()
            .into();
        (
            Arc::new(Self {
                gate: Default::default(),
                sender,
                wake,
                controls,
                expected,
                ledger: Arc::default(),
            }),
            receiver,
        )
    }
    pub fn request_stop(&self, epoch: NonZeroU64, web: Result<WebSettlement, JobError>) -> StopBundle {
        StopBundle::request(epoch, &self.controls, &self.expected, web)
    }
}
impl PackageOwner for ResidentOwner {
    fn quiesce(&self) -> Result<Box<dyn QuiescentPlugins>, JobError> {
        let (reply, response) = mpsc::sync_channel(1);
        self.sender
            .try_send(BeginQuiescence { reply })
            .map_err(|_| JobError::new("owner-unavailable", "Runtime owner is unavailable or saturated"))?;
        (self.wake)();
        let bundle = response
            .recv_timeout(std::time::Duration::from_secs(30))
            .map_err(|_| {
                JobError::new(
                    "owner-unavailable",
                    "Runtime owner did not transfer shutdown tickets before the deadline",
                )
            })??;
        let epoch = bundle.epoch;
        let result = (|| {
            // Settle every transferred owner even if an earlier one failed.
            let ledger = bundle.settle()?;
            if ledger.len() != self.expected.len() || !self.expected.iter().zip(&ledger).all(|(expected, proof)| expected.matches(proof, epoch))
                || self.controls.iter().any(|control| !matches!(control.admission().state(), PluginAdmission::Offline { epoch: stopped } if stopped == epoch)) {
                return Err(JobError::new("runtime-stop-failed", "Runtime teardown failed; package mutation refused and admission remains closed"));
            }
            Ok(ledger)
        })();
        match result {
            Ok(ledger) => {
                *self.ledger.lock().unwrap_or_else(|error| error.into_inner()) = Some(ledger);
                Ok(Box::new(ResidentLease {
                    epoch,
                    gate: self.gate.clone(),
                    controls: self.controls.clone(),
                    expected: Arc::clone(&self.expected),
                    ledger: Arc::clone(&self.ledger),
                    reconciled: false,
                }))
            }
            Err(error) => {
                self.gate.finish(epoch, false);
                Err(error)
            }
        }
    }
}
struct ResidentLease {
    epoch: NonZeroU64,
    gate: AdmissionGate,
    controls: Vec<DriverControl>,
    ledger: Arc<Mutex<Option<Vec<StoppedRuntime>>>>,
    reconciled: bool,
    expected: Arc<[ExpectedRuntime]>,
}
impl ResidentLease {
    fn valid(&self) -> bool {
        matches!(self.gate.state(), PluginAdmission::Closing { epoch } | PluginAdmission::Offline { epoch } if epoch == self.epoch)
            && self.controls.iter().all(|control| matches!(control.admission().state(), PluginAdmission::Offline { epoch } if epoch == self.epoch))
            && self.ledger.lock().unwrap_or_else(|error| error.into_inner()).as_ref().is_some_and(|ledger| {
                ledger.len() == self.expected.len() && self.expected.iter().zip(ledger).all(|(expected, proof)| expected.matches(proof, self.epoch))
            })
    }
}
impl QuiescentPlugins for ResidentLease {
    fn acknowledge_stopped(&mut self, _id: &str) -> Result<(), crikey_package_manager::PackageError> {
        if !self.valid() {
            return Err(crikey_package_manager::PackageError::Install(
                "Runtime stopped ledger unavailable".into(),
            ));
        }
        // The complete all-runtime proof covers every exact bare-ID namespace,
        // including a genuinely new ID with no previous owner. Never prefix-match.
        Ok(())
    }
    fn reconcile(
        &mut self,
        installed: Result<&[crikey_package_manager::InstalledPlugin], &crikey_package_manager::PackageError>,
        configuration: Result<&ConfigStore, &JobError>,
    ) -> Result<(), JobError> {
        let success = self.valid() && installed.is_ok() && configuration.is_ok();
        self.gate.finish(self.epoch, success);
        self.reconciled = success;
        if success {
            Ok(())
        } else {
            Err(JobError::new("reconciliation-failed", "Disk inventory or configuration reconciliation unavailable; plugin admission remains failed-closed"))
        }
    }
}
impl Drop for ResidentLease {
    fn drop(&mut self) {
        if !self.reconciled {
            self.gate.finish(self.epoch, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_preferences::PreferenceWorker;
    use crikey_config::ConfigLayer;
    use crikey_platform::{DirectoryConvention, DirectoryEnvironment, StandardDirectories};
    use crikey_ui::{build_launcher_frame, create_launcher_context, egui, UiCommand};
    use std::time::{Duration, Instant};

    #[test]
    fn package_bounds_do_not_disable_settings_and_full_history_refreshes_mutations() {
        use crate::command_preferences::CompletionState;
        use crikey_app::package_jobs::PackageJobs;
        use crikey_app::CommandPreferencesStore;
        use crikey_platform::PluginKind;
        use crikey_ui::settings_management::Request;

        let directory = ConfigDir::new("bounded-history-refresh");
        let environment = [
            "HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "CRIKEY_CONFIG_DIR",
            "CRIKEY_DATA_DIR",
            "CRIKEY_CACHE_DIR",
            "CRIKEY_STATE_DIR",
        ]
        .into_iter()
        .fold(DirectoryEnvironment::new(), |env, key| {
            env.set(key, directory.root.as_os_str())
        });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap();
        let package = directories
            .plugin_dir(PluginKind::Native)
            .join("dev.example.repositories");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("crikey.toml"),
            include_str!("../../crikey-plugin-model/tests/data/spec-example.crikey.toml"),
        )
        .unwrap();
        let (wake, wakes) = mpsc::channel();
        let config_wake = wake.clone();
        let worker = PreferenceWorker::spawn(
            Arc::new(Mutex::new(CommandPreferencesStore::empty())),
            Some(ConfigStore::load_with_policy(&directories, None).unwrap()),
            directories.clone(),
            Vec::new(),
            None,
            crate::resident_schema_roots(&directories, &[], &[]),
            move || {
                let _ = config_wake.send(());
            },
        )
        .unwrap();
        let mut management = Management::new();
        let oversized = (0..33)
            .map(|id| (PluginKind::Native, directory.root.join(format!("root-{id}"))))
            .collect();
        assert!(management
            .package_worker(PackageJobs::new(
                directories.clone(),
                oversized,
                None,
                worker.package_configuration(),
                Arc::new(|| {}),
            ))
            .is_none());
        assert!(management
            .panel
            .notice
            .starts_with("Package management unavailable"));
        let mut model = LauncherViewModel::new();
        model.activate();
        model.open_settings(None);
        let view = model.view().unwrap().0;
        management.request(Request::Search(String::new()), view, &worker, None);
        receive(&mut management, &worker, view, &wakes);
        assert!(management.panel.authoritative);
        assert!(management
            .panel
            .notice
            .starts_with("Package management unavailable"));
        let jobs = PackageJobs::new(
            directories,
            Vec::new(),
            None,
            worker.package_configuration(),
            Arc::new(move || {
                let _ = wake.send(());
            }),
        )
        .unwrap();
        for _ in 0..127 {
            management.request(Request::Packages, view, &worker, Some(&jobs));
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                while worker.take().is_some() {}
                management.drain(Some((view, crikey_ui::ViewKind::Settings)), &worker, Some(&jobs));
                if management.ids.len() == management.jobs.len()
                    && management.jobs.values().all(|job| job.terminal)
                {
                    break;
                }
                wakes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
            }
        }
        let revision = management.panel.packages_revision;
        let plugin = crikey_core::PluginId("native.dev.example.repositories".into());
        management.request(
            Request::Enable {
                plugin: plugin.clone(),
                enabled: false,
            },
            view,
            &worker,
            Some(&jobs),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            while let Some(completion) = worker.take() {
                assert_eq!(completion.state, CompletionState::Authoritative);
            }
            management.drain(Some((view, crikey_ui::ViewKind::Settings)), &worker, Some(&jobs));
            if management.panel.packages_revision > revision {
                break;
            }
            wakes
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
        }
        assert_eq!(management.ids.len(), 128);
        assert_eq!(
            management
                .panel
                .packages
                .iter()
                .find(|row| row.plugin.as_ref() == Some(&plugin))
                .unwrap()
                .enabled,
            Some(false)
        );
        assert_eq!(
            directory
                .store()
                .get("plugins.native.dev.example.repositories.enabled"),
            Some("false")
        );
    }

    #[test]
    fn unsupported_package_projection_does_not_retry_authority_recovery() {
        use crate::command_preferences::{CompletionState, SettingsOperation};
        use crikey_app::CommandPreferencesStore;
        let directory = ConfigDir::new("unsupported-settings");
        let environment = ["HOME", "APPDATA", "LOCALAPPDATA", "CRIKEY_CONFIG_DIR"]
            .into_iter()
            .fold(DirectoryEnvironment::new(), |env, key| {
                env.set(key, directory.root.as_os_str())
            });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap();
        let root = directories.plugin_dir(crikey_platform::PluginKind::Native);
        std::fs::create_dir_all(root.join("wasm")).unwrap();
        let manifest = include_str!("../../crikey-plugin-model/tests/data/spec-example.crikey.toml")
            .replace("runtime = \"native\"", "runtime = \"wasm\"");
        std::fs::write(root.join("wasm/crikey.toml"), manifest).unwrap();
        std::fs::create_dir_all(root.join("sibling")).unwrap();
        std::fs::write(
            root.join("sibling/crikey.toml"),
            concat!(
                include_str!("../../crikey-plugin-model/tests/data/spec-example.crikey.toml"),
                "\n[[configuration.field]]\nname = \"token\"\ntype = \"string\"\n",
            ),
        )
        .unwrap();
        let plugin = crikey_core::PluginId("native.dev.example.repositories".into());
        let overrides = vec![(
            "plugins.native.dev.example.repositories.settings.token".into(),
            "unsupported-private-canary".into(),
        )];
        let admitted = std::collections::BTreeMap::from([(
            plugin,
            crikey_config::PackageSchemaSource {
                package: root.join("wasm"),
                manifest: std::fs::read_to_string(root.join("wasm/crikey.toml")).unwrap(),
                configuration: None,
            },
        )]);
        let (wake, wakes) = mpsc::channel();
        let worker = PreferenceWorker::spawn(
            Arc::new(Mutex::new(CommandPreferencesStore::empty())),
            Some(ConfigStore::load_with_overrides(&directories, None, &overrides).unwrap()),
            directories,
            overrides,
            None,
            (vec![(crikey_platform::PluginKind::Native, root)], admitted),
            move || {
                let _ = wake.send(());
            },
        )
        .unwrap();
        let mut model = LauncherViewModel::new();
        model.activate();
        model.open_settings(None);
        let view = model.view().unwrap().0;
        let mut management = Management::new();
        management.search(
            view,
            SettingsOperation::Search { text: String::new() },
            &worker,
            None,
        );
        receive(&mut management, &worker, view, &wakes);
        management.configuration_unavailable(false);
        management.search(
            view,
            SettingsOperation::BrowsePlugin {
                plugin: crikey_core::PluginId("native.dev.example.repositories".into()),
            },
            &worker,
            None,
        );
        receive(&mut management, &worker, view, &wakes);
        assert!(management.panel.authoritative);
        assert!(management
            .panel
            .edit_notice
            .contains("no supported settings declaration"));
        assert!(management.panel.fields.iter().all(
            |field| !field.key.ends_with(".token") && !field.value.contains("unsupported-private-canary")
        ));
        management.configuration_loaded(false, true, Some((view, crikey_ui::ViewKind::Settings)), &worker);
        assert!(
            !management.panel.loading,
            "projection refusal must not enqueue another Browse"
        );
        while let Some(completion) = worker.take() {
            assert_eq!(completion.state, CompletionState::Authoritative);
        }
    }

    #[test]
    fn metadata_budget_refusal_does_not_retry_a_successful_authority_reload() {
        use crate::command_preferences::SettingsOperation;
        use crikey_app::CommandPreferencesStore;
        let directory = ConfigDir::new("settings-metadata-budget");
        let environment = ["HOME", "APPDATA", "LOCALAPPDATA", "CRIKEY_CONFIG_DIR"]
            .into_iter()
            .fold(DirectoryEnvironment::new(), |env, key| {
                env.set(key, directory.root.as_os_str())
            });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap();
        let root = directory.root.join("packages");
        for id in 0..16 {
            let package = root.join(format!("large-{id}"));
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join("crikey.toml"), format!(
                "manifest-version = 1\n[plugin]\nid = \"metadata-budget-{id}\"\nname = \"Metadata\"\nversion = \"1.0.0\"\nruntime = \"native\"\n[[configuration.field]]\nname = \"visible\"\ntype = \"string\"\ndescription = \"{}\"\n", "x".repeat(80_000)
            )).unwrap();
        }
        let (wake, wakes) = mpsc::channel();
        let worker = PreferenceWorker::spawn(
            Arc::new(Mutex::new(CommandPreferencesStore::empty())),
            Some(ConfigStore::load_with_policy(&directories, None).unwrap()),
            directories,
            Vec::new(),
            None,
            vec![(crikey_platform::PluginKind::Native, root)],
            move || {
                let _ = wake.send(());
            },
        )
        .unwrap();
        let mut model = LauncherViewModel::new();
        model.activate();
        model.open_settings(None);
        let view = model.view().unwrap().0;
        let mut management = Management::new();
        management.search(
            view,
            SettingsOperation::Search { text: String::new() },
            &worker,
            None,
        );
        receive(&mut management, &worker, view, &wakes);
        assert!(management.panel.authoritative);
        assert!(management.panel.edit_notice.contains("exceeds display limits"));
        management.configuration_loaded(false, true, Some((view, crikey_ui::ViewKind::Settings)), &worker);
        assert!(!management.panel.loading);
    }

    struct RecordingHotkeys {
        held: Arc<Mutex<std::collections::BTreeSet<String>>>,
        handler: Arc<Mutex<Option<crikey_platform::HotkeyActivationHandler>>>,
        releases: mpsc::Sender<String>,
    }
    impl crikey_platform::HotkeyService for RecordingHotkeys {
        fn register(&mut self, binding: &crikey_platform::HotkeyBinding) -> crikey_core::Result<()> {
            self.held.lock().unwrap().insert(binding.accelerator.clone());
            Ok(())
        }
        fn unregister(&mut self, binding: &crikey_platform::HotkeyBinding) -> crikey_core::Result<()> {
            self.held.lock().unwrap().remove(&binding.accelerator);
            self.releases.send(binding.accelerator.clone()).unwrap();
            Ok(())
        }
        fn set_activation_handler(&mut self, handler: Option<crikey_platform::HotkeyActivationHandler>) {
            *self.handler.lock().unwrap() = handler;
        }
    }

    #[test]
    fn accepted_package_mutation_revokes_actual_command_grabs_after_configuration_fault() {
        use crate::command_preferences::{CompletionState, Request};
        use crikey_app::package_jobs::{
            PackageConfiguration, PackageJobs, PackageOperation, ResidentPackageAccess,
        };
        use crikey_app::{
            CommandPreferencesSnapshot, CommandPreferencesStore, DisabledPlugins, NativeDriver,
            NativeProvider, PipelineConfig, QueryPipeline,
        };
        use crikey_config::command_preferences::{CommandPreference, CommandPreferences};
        use crikey_core::{command::CommandRef, Generation, PluginId};
        use crikey_platform::{HotkeyBinding, PluginKind};

        for failed_stop in [false, true] {
            struct GatedConfiguration {
                inner: Arc<dyn PackageConfiguration>,
                gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
            }
            impl PackageConfiguration for GatedConfiguration {
                fn load(&self) -> Result<ConfigStore, JobError> {
                    let config = self.inner.load()?;
                    if let Some((entered, release)) = self.gate.lock().unwrap().take() {
                        entered.send(()).unwrap();
                        release.recv_timeout(Duration::from_secs(10)).unwrap();
                    }
                    Ok(config)
                }
                fn set_plugin_enabled(
                    &self,
                    plugin: &PluginId,
                    enabled: bool,
                ) -> Result<ConfigStore, JobError> {
                    self.inner.set_plugin_enabled(plugin, enabled)
                }
                fn reconcile_package(
                    &self,
                    package: &crikey_package_manager::InstalledPlugin,
                    installed: bool,
                ) -> Result<ConfigStore, JobError> {
                    self.inner.reconcile_package(package, installed)
                }
            }
            let directory = ConfigDir::new("accepted-package-configuration-fault");
            let environment = [
                "HOME",
                "APPDATA",
                "LOCALAPPDATA",
                "CRIKEY_CONFIG_DIR",
                "CRIKEY_DATA_DIR",
                "CRIKEY_CACHE_DIR",
                "CRIKEY_STATE_DIR",
            ]
            .into_iter()
            .fold(DirectoryEnvironment::new(), |env, key| {
                env.set(key, directory.root.as_os_str())
            });
            let directories =
                StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap();
            let package = directories.plugin_dir(PluginKind::Native).join("package-revoke");
            std::fs::create_dir_all(&package).unwrap();
            let executable = crate::native_fixture::write_native_payload(&package);
            std::fs::write(package.join("crikey.toml"), format!(
            "manifest-version = 1\n[plugin]\nid = \"package-revoke\"\nname = \"Package revoke\"\nversion = \"1.0.0\"\nruntime = \"native\"\nentrypoint = \"{executable}\"\n"
        )).unwrap();
            // Negotiate commands_v1 through the existing SDK conformance mode;
            // both declarations and their executable catalog must be real.
            std::fs::write(package.join("conformance-mode"), "acceptance").unwrap();
            let plugin = PluginId("native.package-revoke".into());
            let schema_plugin = PluginId("native.schema-owner".into());
            let first = directory.root.join("first-native");
            let managed = directories.plugin_dir(PluginKind::Native);
            let schema_entrypoint =
                crate::native_fixture::write_native_payload(&managed.join("schema-owner"));
            for (root, entrypoint, secret) in [
                // A deliberately lacks its selected file, preserving the real
                // provider-admission guard exercised by this regression.
                (&first, "bin/missing-native-entrypoint".to_owned(), false),
                (&managed, schema_entrypoint, true),
            ] {
                std::fs::create_dir_all(root.join("schema-owner")).unwrap();
                std::fs::write(root.join("schema-owner/crikey.toml"), format!(
                "manifest-version = 1\n[plugin]\nid = \"schema-owner\"\nname = \"Schema owner\"\nversion = \"1.0.0\"\nruntime = \"native\"\nentrypoint = \"{entrypoint}\"\n[[configuration.field]]\nname = \"token\"\ntype = \"string\"\nsecret = {secret}\n"
            )).unwrap();
            }
            let private_key = "plugins.native.schema-owner.settings.token";
            let overrides = vec![(private_key.to_owned(), "unrelated-private-canary".to_owned())];
            let mut pipeline = QueryPipeline::new(PipelineConfig::default());
            let mut provider = NativeProvider::load(
                &mut pipeline,
                &[first.clone(), managed],
                &DisabledPlugins::default(),
            );
            assert!(provider.plugins().contains(&plugin) && provider.plugins().contains(&schema_plugin));
            let admitted = provider.take_configuration_packages();
            provider
                .request_catalog_build(&plugin, 1, Generation::ZERO)
                .unwrap();
            let driver = NativeDriver::spawn(provider, pipeline, Box::new(|_| {}));
            let (catalog_wake, catalog_wakes) = mpsc::channel();
            driver.set_wake(move || {
                let _ = catalog_wake.send(());
            });
            let control = driver.control();
            let (wake, wakes) = mpsc::channel();
            let mut worker = PreferenceWorker::spawn(
                Arc::new(Mutex::new(CommandPreferencesStore::empty())),
                Some(ConfigStore::load_with_overrides(&directories, None, &overrides).unwrap()),
                directories.clone(),
                overrides,
                None,
                (
                    crate::resident_schema_roots(&directories, &[], &[first]),
                    admitted,
                ),
                move || {
                    let _ = wake.send(());
                },
            )
            .unwrap();
            let mut management = Management::new();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(completion) = worker.take() {
                    assert!(management.observe_configuration_authority(completion.state));
                    break;
                }
                wakes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
            }
            let mut search = crikey_app::SearchService::new(crikey_app::App::new());
            let reference = CommandRef {
                provider_id: plugin.clone(),
                command_id: "conformance-one".into(),
            };
            let mut catalog_state = crikey_app::OrdinaryProviderState::Pending;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let results = driver.take_catalog_results();
                if !results.is_empty() {
                    assert_eq!(results.len(), 1);
                    let crikey_app::CatalogBuildResult::Complete(build) = results.into_iter().next().unwrap()
                    else {
                        panic!("real native catalog did not complete")
                    };
                    assert_eq!(build.plugin, plugin);
                    assert_eq!(build.instance, 1);
                    assert_eq!(build.generation, Generation::ZERO);
                    assert!(build
                        .items
                        .iter()
                        .any(|item| item.plugin_id == plugin && item.stable_id.0 == "catalog-1"));
                    crate::accept_catalog_build(&mut search, build, &mut catalog_state).unwrap();
                    break;
                }
                catalog_wakes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
            }
            // The public snapshot carries the driver's actual originating
            // worker/release evidence; never manufacture that private proof.
            let snapshot = driver
                .command_snapshot(&plugin)
                .expect("catalog command publication");
            assert_eq!(snapshot.status, crikey_app::NativeCommandStatus::Ready);
            assert_eq!(snapshot.instance, 1);
            assert_eq!(snapshot.generation, Generation::ZERO);
            assert!(snapshot
                .declarations
                .iter()
                .any(|declaration| declaration.reference == reference));
            search.intake_native_commands(&snapshot).unwrap();
            assert!(search.command_snapshot().commands.contains_key(&reference));
            let preferences = Arc::new(CommandPreferencesSnapshot {
                revision: 1,
                layer: None,
                preferences: CommandPreferences {
                    records: vec![CommandPreference {
                        reference: reference.clone(),
                        hidden: false,
                        alias: None,
                        hotkey: Some("Ctrl+A".into()),
                    }],
                    ..Default::default()
                },
            });
            let held = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
            let handler = Arc::new(Mutex::new(None));
            let (releases, released) = mpsc::channel();
            let (hotkey_wake, hotkey_wakes) = mpsc::channel();
            let mut hotkeys = crikey_app::CommandHotkeys::new(
                {
                    let held = Arc::clone(&held);
                    let handler = Arc::clone(&handler);
                    move || {
                        Ok(Box::new(RecordingHotkeys {
                            held,
                            handler,
                            releases,
                        }))
                    }
                },
                move || {
                    let _ = hotkey_wake.send(());
                },
            );
            hotkeys.reconcile(
                search.command_snapshot(),
                Arc::clone(&preferences),
                Some("Ctrl+C".into()),
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            while hotkeys
                .active_binding(&crikey_app::BindingOwner::Command(reference.clone()))
                .is_none()
                || hotkeys
                    .active_binding(&crikey_app::BindingOwner::Launcher)
                    .is_none()
            {
                hotkey_wakes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
            }
            let _ = hotkeys.take_report();
            handler.lock().unwrap().as_ref().unwrap()(&HotkeyBinding {
                accelerator: "Ctrl+A".into(),
            });
            let stale = hotkeys.drain_events().pop().unwrap();

            let (owner, requests) = ResidentOwner::new(vec![control.clone()], Arc::new(|| {}));
            let lock = Arc::new(crikey_package_manager::LauncherLock::acquire(&directories).unwrap());
            let (loaded, loads) = mpsc::channel();
            let (release, releases) = mpsc::channel();
            let configuration = Arc::new(GatedConfiguration {
                inner: worker.package_configuration(),
                gate: Mutex::new(Some((loaded, releases))),
            });
            let (package_wake, package_wakes) = mpsc::channel();
            let mut jobs = PackageJobs::new(
                directories.clone(),
                Vec::new(),
                Some(ResidentPackageAccess::new(lock, owner.clone())),
                configuration,
                Arc::new(move || {
                    let _ = package_wake.send(());
                }),
            )
            .unwrap();
            let job = jobs
                .submit(PackageOperation::Remove {
                    kind: PluginKind::Native,
                    id: "package-revoke".into(),
                })
                .unwrap();
            loads.recv_timeout(Duration::from_secs(10)).unwrap();
            // Drain the successful admission load before introducing the external fault.
            loop {
                if worker.take().is_some() {
                    break;
                }
                wakes.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            std::fs::write(directories.config_dir().join("config.toml"), "[invalid").unwrap();
            worker.submit(Request::Poll).unwrap();
            loop {
                if let Some(completion) = worker.take() {
                    assert_eq!(completion.state, CompletionState::Unavailable);
                    assert!(!management.observe_configuration_authority(completion.state));
                    break;
                }
                wakes.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            release.send(()).unwrap();
            let request = requests.recv_timeout(Duration::from_secs(10)).unwrap();
            let epoch = NonZeroU64::new(1).unwrap();
            owner.gate.close(epoch).unwrap();
            control.admission().close(epoch).unwrap();
            retire_package_commands(
                &mut search,
                &worker,
                &hotkeys,
                &[plugin.clone(), schema_plugin.clone()],
            )
            .unwrap();
            let mut bundle = owner.request_stop(epoch, Ok(WebSettlement::NoOwner));
            bundle.failed |= failed_stop;
            assert!(request.reply.send(Ok(bundle)).is_ok());
            assert_eq!(released.recv_timeout(Duration::from_secs(3)).unwrap(), "Ctrl+A");
            assert_eq!(
                *held.lock().unwrap(),
                std::collections::BTreeSet::from(["Ctrl+C".into()])
            );
            handler.lock().unwrap().as_ref().unwrap()(&HotkeyBinding {
                accelerator: "Ctrl+A".into(),
            });
            handler.lock().unwrap().as_ref().unwrap()(&HotkeyBinding {
                accelerator: "Ctrl+C".into(),
            });
            let events = hotkeys.drain_events();
            assert_eq!(events.len(), 1);
            assert!(hotkeys
                .resolve_event(&stale, &search.command_snapshot(), &preferences)
                .is_none());
            assert_eq!(
                hotkeys.resolve_event(&events[0], &search.command_snapshot(), &preferences),
                Some(crikey_app::HotkeyDispatch::Launcher)
            );
            search.set_command_owner_enabled(&plugin, true).unwrap();
            search.intake_native_commands(&snapshot).unwrap();
            assert!(
                !search.command_snapshot().commands.contains_key(&reference),
                "permanent package withdrawal must remove retained command metadata"
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                // Like Management::drain, acknowledge the coalesced snapshot
                // before waiting. A read-only snapshot does not rearm wakes.
                if jobs
                    .drain_events(128)
                    .into_iter()
                    .any(|snapshot| snapshot.id == job && snapshot.outcome.is_some())
                {
                    break;
                }
                package_wakes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
            }
            assert_eq!(package.exists(), failed_stop);
            // Neither successful unrelated mutation nor failed quiescence may
            // change the unchanged schema-owner from admitted B to skipped A.
            std::fs::write(directories.config_dir().join("config.toml"), "").unwrap();
            let mut model = LauncherViewModel::new();
            model.activate();
            model.open_settings(None);
            let view = model.view().unwrap().0;
            management.search(
                view,
                crate::command_preferences::SettingsOperation::BrowsePlugin {
                    plugin: schema_plugin,
                },
                &worker,
                None,
            );
            receive(&mut management, &worker, view, &wakes);
            let field = management
                .panel
                .fields
                .iter()
                .find(|field| field.key == private_key)
                .unwrap();
            assert!(field.secret && field.value.is_empty());
            assert!(management
                .panel
                .fields
                .iter()
                .all(|field| !field.value.contains("unrelated-private-canary")));
            jobs.shutdown().unwrap();
            worker.take_shutdown().unwrap().join().unwrap();
            assert!(hotkeys.shutdown().is_empty());
        }
    }

    #[test]
    fn quit_without_package_worker_settles_real_driver_and_signals_completion() {
        use crikey_app::{DisabledPlugins, NativeDriver, NativeProvider, PipelineConfig, QueryPipeline};
        let directory = ConfigDir::new("quit-without-package-worker");
        let environment = [
            "HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "CRIKEY_CONFIG_DIR",
            "CRIKEY_DATA_DIR",
            "CRIKEY_CACHE_DIR",
            "CRIKEY_STATE_DIR",
        ]
        .into_iter()
        .fold(DirectoryEnvironment::new(), |env, key| {
            env.set(key, directory.root.as_os_str())
        });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap();
        let lock = Arc::new(crikey_package_manager::LauncherLock::acquire(&directories).unwrap());
        let mut pipeline = QueryPipeline::new(PipelineConfig::default());
        let provider = NativeProvider::load(&mut pipeline, &[], &DisabledPlugins::default());
        let driver = NativeDriver::spawn(provider, pipeline, Box::new(|_| {}));
        let control = driver.control();
        let (owner, _) = ResidentOwner::new(vec![control.clone()], Arc::new(|| {}));
        assert!(matches!(residency(&UiEffect::Quit), Some(Residency::Exit)));
        let epoch = NonZeroU64::new(1).unwrap();
        owner.gate.close(epoch).unwrap();
        let bundle = owner.request_stop(epoch, Ok(WebSettlement::NoOwner));
        let (done, result) = mpsc::sync_channel(1);
        let (wake, wakes) = mpsc::channel();
        let shutdown = spawn_package_shutdown(None, bundle, lock, done, move || {
            wake.send(()).unwrap();
        });
        assert_eq!(result.recv_timeout(Duration::from_secs(10)).unwrap(), Ok(()));
        wakes.recv_timeout(Duration::from_secs(3)).unwrap();
        shutdown.join().unwrap();
        assert!(matches!(
            control.admission().state(),
            PluginAdmission::Offline { .. }
        ));
    }

    #[test]
    fn package_failure_notice_requires_evidence_of_a_persisted_write() {
        use crikey_app::package_jobs::{JobOutcome, JobPhase};
        let mut management = Management::new();
        for operation in ["enable", "disable"] {
            for code in ["not-found", "configuration-load", "configuration-save"] {
                // A previous successful write must not leave a saved acknowledgement
                // visible for the new, pre-write failure.
                management.panel.notice = "Configuration saved".into();
                let outcome = JobOutcome::Failed {
                    error: JobError::new(code, "original failure details"),
                    reconciliation: None,
                    restart_required: true,
                };
                let status =
                    management.package_job_status(operation, Some(&outcome), JobPhase::Terminal, None);
                assert_eq!(&*status, "original failure details");
                assert_eq!(&*management.panel.notice, "Operation failed; see job details");
            }
            for restart_required in [false, true] {
                let outcome = JobOutcome::Failed {
                    error: JobError::new("configuration-persisted-reload", "reload failure details"),
                    reconciliation: None,
                    restart_required,
                };
                let status =
                    management.package_job_status(operation, Some(&outcome), JobPhase::Terminal, None);
                assert_eq!(&*status, "reload failure details");
                assert_eq!(
                    &*management.panel.notice,
                    "Configuration was persisted but effective reload failed; next launch required",
                );
            }
        }
    }

    #[test]
    fn package_failure_notice_preserves_runtime_closure_and_reconciliation_priority() {
        use crikey_app::package_jobs::{JobOutcome, JobPhase};
        let mut management = Management::new();
        management.panel.runtime_state = crikey_ui::settings_management::RuntimeState::Offline;
        for operation in ["install", "remove"] {
            let outcome = JobOutcome::Failed {
                error: JobError::new("install", "original package error"),
                reconciliation: None,
                restart_required: true,
            };
            let status = management.package_job_status(operation, Some(&outcome), JobPhase::Terminal, None);
            assert_eq!(&*status, "original package error");
            assert_eq!(
                &*management.panel.notice,
                "Package operation failed; third-party runtimes remain closed until next launch",
            );
        }
        for operation in ["install", "remove", "enable", "disable"] {
            let outcome = JobOutcome::Failed {
                error: JobError::new("configuration-persisted-reload", "original operation error"),
                reconciliation: Some(JobError::new("reconcile", "reconciliation details")),
                restart_required: true,
            };
            let status = management.package_job_status(operation, Some(&outcome), JobPhase::Terminal, None);
            assert!(status.contains("original operation error"));
            assert!(status.contains("reconciliation details"));
            assert_eq!(
                &*management.panel.notice,
                "Reconciliation failed; plugin admission remains failed-closed",
            );
        }
    }
    #[test]
    fn operator_discovered_packages_remain_configurable_but_are_not_managed_targets() {
        use crikey_app::package_jobs::{JobOutcome, PackageRow};
        use crikey_platform::PluginKind;
        use crikey_ui::settings_management::Request;
        let plugin = crikey_core::PluginId("native.operator".into());
        let mut management = Management::new();
        management.observe_package_outcome(&JobOutcome::Completed {
            report: Arc::from(""),
            restart_required: false,
            details_truncated: false,
            rows: Some(Arc::from([PackageRow {
                package_id: "operator".into(),
                plugin: Some(plugin.clone()),
                kind: Some(PluginKind::Native),
                name: String::new(),
                version: "1".into(),
                summary: String::new(),
                installed: false,
                enabled: Some(true),
            }])),
        });
        assert!(management.current_package_target(&Request::Enable {
            plugin,
            enabled: false
        }));
        assert!(!management.current_package_target(&Request::Remove {
            kind: PluginKind::Native,
            id: "operator".into()
        }));
        assert!(!management.current_package_target(&Request::Install("operator".into())));
        use crikey_ui::settings_management::PackageDetailsTarget;
        assert!(
            management.current_package_target(&Request::Details(PackageDetailsTarget::Local {
                kind: PluginKind::Native,
                id: "operator".into(),
            }))
        );
        assert!(
            !management.current_package_target(&Request::Details(PackageDetailsTarget::Local {
                kind: PluginKind::Legacy,
                id: "operator".into(),
            }))
        );
        assert!(
            !management.current_package_target(&Request::Details(PackageDetailsTarget::Index {
                id: "operator".into(),
            }))
        );
    }

    #[test]
    fn authoritative_empty_packages_withdraw_action_targets_but_failures_do_not() {
        use crikey_app::package_jobs::{JobOutcome, PackageRow};
        use crikey_platform::PluginKind;
        let completed = |rows| JobOutcome::Completed {
            report: Arc::from(""),
            rows,
            restart_required: false,
            details_truncated: false,
        };
        let mut management = Management::new();
        management.observe_package_outcome(&completed(Some(Arc::from([
            PackageRow {
                package_id: "sample".into(),
                plugin: Some(crikey_core::PluginId("native.sample".into())),
                kind: Some(PluginKind::Native),
                name: "Sample".into(),
                version: "1".into(),
                summary: String::new(),
                installed: true,
                enabled: Some(true),
            },
            PackageRow {
                package_id: "available".into(),
                plugin: None,
                kind: Some(PluginKind::Native),
                name: "Available".into(),
                version: "2".into(),
                summary: String::new(),
                installed: false,
                enabled: None,
            },
        ]))));
        assert_eq!(
            management.panel.packages[0].plugin.as_ref().unwrap().0,
            "native.sample"
        );
        assert_eq!(management.panel.packages[0].kind, Some(PluginKind::Native));
        let remove = crikey_ui::settings_management::Request::Remove {
            kind: PluginKind::Native,
            id: "sample".into(),
        };
        let enable = crikey_ui::settings_management::Request::Enable {
            plugin: crikey_core::PluginId("native.sample".into()),
            enabled: false,
        };
        let install = crikey_ui::settings_management::Request::Install("available".into());
        assert!(management.current_package_target(&remove));
        assert!(management.current_package_target(&enable));
        assert!(management.current_package_target(&install));
        let populated_revision = management.panel.packages_revision;
        management.observe_package_outcome(&completed(None));
        management.observe_package_outcome(&JobOutcome::Failed {
            error: JobError::new("inventory-unavailable", "Inventory unavailable"),
            reconciliation: None,
            restart_required: false,
        });
        assert_eq!(
            management.panel.packages.len(),
            2,
            "non-row and failed operations are not inventory authority"
        );
        assert_eq!(management.panel.packages_revision, populated_revision);
        management.observe_package_outcome(&completed(Some(Arc::from([]))));
        assert!(
            management.panel.packages.is_empty(),
            "old remove/enable/install targets must disappear"
        );
        assert!(!management.current_package_target(&remove));
        assert!(!management.current_package_target(&enable));
        assert!(!management.current_package_target(&install));
        assert!(
            management.panel.packages_revision > populated_revision,
            "old destructive confirmations must expire"
        );
    }

    #[test]
    fn shared_launcher_metadata_remains_reachable_by_category_and_deep_link() {
        use crate::command_preferences::PreferenceWorker;
        use crikey_app::CommandPreferencesStore;
        use crikey_ui::settings_management::Category;
        use std::time::{Duration, Instant};

        fn receive_projection(
            management: &mut Management,
            worker: &PreferenceWorker,
            view: crikey_ui::ViewId,
            wakes: &mpsc::Receiver<()>,
        ) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                while worker.take().is_some() {}
                management.drain(Some((view, crikey_ui::ViewKind::Settings)), worker, None);
                if !management.panel.loading {
                    assert!(
                        management.panel.authoritative,
                        "real authority must approve the projection"
                    );
                    return;
                }
                wakes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("configuration authority must complete the correlated search");
            }
        }

        let directory = ConfigDir::new("canonical-categories");
        let environment = [
            "HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "CRIKEY_CONFIG_DIR",
            "CRIKEY_DATA_DIR",
            "CRIKEY_CACHE_DIR",
            "CRIKEY_STATE_DIR",
        ]
        .into_iter()
        .fold(DirectoryEnvironment::new(), |environment, variable| {
            environment.set(variable, directory.root.as_os_str())
        });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment)
            .expect("isolated configuration directories");
        let config = ConfigStore::load_with_policy(&directories, None).expect("real configuration");
        let (wake, wakes) = mpsc::channel();
        let mut worker = PreferenceWorker::spawn(
            Arc::new(Mutex::new(CommandPreferencesStore::empty())),
            Some(config),
            directories,
            Vec::new(),
            None,
            Vec::new(),
            move || {
                let _ = wake.send(());
            },
        )
        .expect("real configuration authority");
        let mut model = LauncherViewModel::new();
        model.activate();
        model.open_settings(None);
        let view = model.view().expect("settings view").0;
        let mut management = Management::new();

        // These are the approved user-facing destinations, not replacement
        // metadata: every request and returned field below uses the real shared
        // declarations and the production authority/consumer projection.
        for (key, destination) in [
            (KEY_ACTIVATION_HOTKEY, Category::Keyboard),
            (KEY_MAX_RESULTS, Category::Launcher),
            (crikey_config::KEY_PROFILE, Category::Launcher),
            (KEY_SHOW_HINTS, Category::Appearance),
            (KEY_ROUNDED_CORNERS, Category::Appearance),
            ("launcher.preview-split", Category::Appearance),
            ("launcher.resume-delay-ms", Category::Launcher),
            ("launcher.query-history", Category::PrivacyHistory),
            ("launcher.command-home", Category::Launcher),
            (crikey_config::KEY_THEME, Category::Appearance),
            (crikey_config::KEY_INTERFACE_SIZE, Category::Appearance),
            (crikey_config::KEY_RESULT_DENSITY, Category::Appearance),
            (crikey_config::KEY_THEME_OVERRIDES, Category::Appearance),
            (crikey_config::KEY_NAVIGATION_STYLE, Category::Keyboard),
            (crikey_config::KEY_NAVIGATION_BINDINGS, Category::Keyboard),
        ] {
            let declaration =
                crikey_app::launcher_settings::declaration(key).expect("shared launcher declaration");
            assert!(management.route_focus(view, Some(declaration.navigation_target), &worker));
            receive_projection(&mut management, &worker, view, &wakes);
            assert_eq!(
                management.panel.category, destination,
                "deep-link destination for {key}"
            );
            assert!(
                management.panel.fields.iter().any(|field| {
                    field.key == declaration.key && field.category == management.panel.category.label()
                }),
                "the deep-linked field must survive the selected category filter: {key}"
            );
            let field = management
                .panel
                .fields
                .iter()
                .find(|field| field.key == key)
                .unwrap();
            assert_eq!(field.max_bytes, declaration.max_edit_bytes());
            if let crikey_app::launcher_settings::Control::Choice { options } = declaration.control {
                assert_eq!(field.control, crikey_ui::SettingControl::Choice { options });
            }
            if key == crikey_config::KEY_NAVIGATION_BINDINGS {
                assert_eq!(field.control, crikey_ui::SettingControl::Text);
                assert_eq!(field.max_bytes, 8192);
            }

            management.select_category(view, destination, &worker);
            receive_projection(&mut management, &worker, view, &wakes);
            assert!(
                management.panel.fields.iter().any(|field| {
                    field.key == declaration.key && field.category == management.panel.category.label()
                }),
                "direct category navigation must also expose the shared field: {key}"
            );
        }
        worker
            .take_shutdown()
            .expect("authority shutdown ticket")
            .join()
            .expect("authority shutdown");
    }

    #[test]
    fn optional_plugin_boolean_stays_unset_until_saved_then_refreshes_as_a_toggle() {
        use crate::command_preferences::{PreferenceWorker, SettingsOperation, SettingsTarget};
        use crikey_app::CommandPreferencesStore;
        use std::time::{Duration, Instant};

        fn receive_projection(
            management: &mut Management,
            worker: &PreferenceWorker,
            view: crikey_ui::ViewId,
            wakes: &mpsc::Receiver<()>,
        ) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                while worker.take().is_some() {}
                management.drain(Some((view, crikey_ui::ViewKind::Settings)), worker, None);
                if !management.panel.loading {
                    assert!(management.panel.authoritative);
                    return;
                }
                wakes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("real settings request and any post-save refresh must complete");
            }
        }

        let directory = ConfigDir::new("optional-plugin-boolean");
        let environment = [
            "HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "CRIKEY_CONFIG_DIR",
            "CRIKEY_DATA_DIR",
            "CRIKEY_CACHE_DIR",
            "CRIKEY_STATE_DIR",
        ]
        .into_iter()
        .fold(DirectoryEnvironment::new(), |environment, variable| {
            environment.set(variable, directory.root.as_os_str())
        });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment)
            .expect("isolated configuration directories");
        let root = directory.root.join("packages");
        let package = root.join("fixture");
        std::fs::create_dir_all(&package).expect("plugin fixture directory");
        std::fs::write(
            package.join("crikey.toml"),
            concat!(
                include_str!("../../crikey-plugin-model/tests/data/spec-example.crikey.toml"),
                "\n[[configuration.field]]\nname = \"optional\"\ntype = \"boolean\"\n",
            ),
        )
        .expect("optional boolean declaration without a default");
        let plugin = crikey_core::PluginId("native.dev.example.repositories".into());
        let key = format!("plugins.{}.settings.optional", plugin.0);
        let config = ConfigStore::load_with_policy(&directories, None).expect("real configuration");
        assert_eq!(config.get(&key), None);
        let (wake, wakes) = mpsc::channel();
        let mut worker = PreferenceWorker::spawn(
            Arc::new(Mutex::new(CommandPreferencesStore::empty())),
            Some(config),
            directories,
            Vec::new(),
            None,
            vec![(crikey_platform::PluginKind::Native, root)],
            move || {
                let _ = wake.send(());
            },
        )
        .expect("real configuration authority");
        let mut model = LauncherViewModel::new();
        model.activate();
        model.open_settings(None);
        let view = model.view().expect("settings view").0;
        let mut management = Management::new();
        management.search(
            view,
            SettingsOperation::Search { text: String::new() },
            &worker,
            None,
        );
        receive_projection(&mut management, &worker, view, &wakes);
        let field = management
            .panel
            .fields
            .iter()
            .find(|field| field.key == key)
            .unwrap();
        assert!(field.value_available);
        assert_eq!(field.plugin.as_ref(), Some(&plugin));
        assert_eq!(field.value, "");
        assert_eq!(field.source, "unset");
        assert_eq!(
            field.control,
            crikey_ui::SettingControl::Text,
            "unset must expose the existing text editor and Save"
        );
        assert_eq!(
            directory.store().get(&key),
            None,
            "viewing must not supply a value"
        );
        let launcher = management
            .panel
            .fields
            .iter()
            .find(|field| field.key == KEY_ROUNDED_CORNERS)
            .unwrap();
        assert_eq!(
            launcher.control,
            crikey_ui::SettingControl::Toggle { on: true },
            "launcher defaults remain checkboxes"
        );

        // The first text edit can set true, rather than first having to uncheck
        // a fabricated true value. The production save response triggers another
        // authority search, which replaces the text editor with a checkbox.
        for (setting, target, values) in [
            (key.as_str(), Some(plugin.clone()), [true, false, true]),
            (KEY_ROUNDED_CORNERS, None, [false, true, false]),
        ] {
            for value in values {
                management.search(
                    view,
                    SettingsOperation::Edit {
                        key: setting.to_owned(),
                        target: target.clone().map_or(SettingsTarget::UserGlobal, |plugin| {
                            SettingsTarget::PluginUser { plugin }
                        }),
                        draft: value.to_string(),
                    },
                    &worker,
                    Some((management.panel.config, management.panel.schema)),
                );
                receive_projection(&mut management, &worker, view, &wakes);
                assert!(management.panel.edit_notice.starts_with("Saved."));
                let field = management
                    .panel
                    .fields
                    .iter()
                    .find(|field| field.key == setting)
                    .unwrap();
                assert_eq!(field.value, value.to_string());
                assert_eq!(field.control, crikey_ui::SettingControl::Toggle { on: value });
                assert_eq!(
                    field.source,
                    if target.is_some() {
                        "user-plugin"
                    } else {
                        "user-global"
                    }
                );
                assert_eq!(directory.store().get(setting), Some(value.to_string().as_str()));
            }
        }
        worker
            .take_shutdown()
            .expect("authority shutdown ticket")
            .join()
            .expect("authority shutdown");
    }

    fn receive(
        management: &mut Management,
        worker: &PreferenceWorker,
        view: crikey_ui::ViewId,
        wakes: &mpsc::Receiver<()>,
    ) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            while worker.take().is_some() {}
            management.drain(Some((view, crikey_ui::ViewKind::Settings)), worker, None);
            if !management.panel.loading {
                return;
            }
            wakes
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("real settings response");
        }
    }

    struct SettingsPaint {
        output: egui::FullOutput,
        requests: Vec<crikey_ui::settings_management::Request>,
        continuations: Vec<u64>,
    }
    impl SettingsPaint {
        fn only_request(&self) -> &crikey_ui::settings_management::Request {
            assert_eq!(
                self.requests.len(),
                1,
                "one user commit must produce one Settings intent"
            );
            &self.requests[0]
        }
        fn dispatch(
            &mut self,
            model: &mut LauncherViewModel,
            management: &mut Management,
            view: crikey_ui::ViewId,
            worker: &PreferenceWorker,
            jobs: &crikey_app::package_jobs::PackageJobs,
        ) {
            for request in self.requests.drain(..) {
                management.request(request, view, worker, Some(jobs));
            }
            // The real host enqueues all effects before acknowledging the
            // renderer's continuation; persistence receipts remain separate.
            for token in self.continuations.drain(..) {
                model.finish_input_batch(token);
            }
        }
    }

    fn consume_settings_command(
        model: &mut LauncherViewModel,
        command: UiCommand,
        requests: &mut Vec<crikey_ui::settings_management::Request>,
        continuations: &mut Vec<u64>,
    ) {
        match model.apply(command) {
            Some(UiEffect::InputBatch {
                continuation,
                commands,
            }) => {
                let before = requests.len();
                for command in commands {
                    consume_settings_command(model, command, requests, continuations);
                }
                if let Some(token) = continuation {
                    if requests.len() == before {
                        model.finish_input_batch(token);
                    } else {
                        continuations.push(token);
                    }
                }
            }
            Some(UiEffect::ManageSettings(request)) => requests.push(request),
            Some(effect) => panic!("unexpected Settings renderer host effect: {effect:?}"),
            None => (),
        }
    }

    fn paint(
        context: &egui::Context,
        model: &mut LauncherViewModel,
        panel: &crikey_ui::settings_management::Panel,
        view: &mut crikey_ui::ViewModel,
        events: Vec<egui::Event>,
    ) -> SettingsPaint {
        model.set_settings_management(panel.clone());
        if let Some(current) = model.frame() {
            *view = current;
        }
        let rendered = build_launcher_frame(
            context,
            egui::RawInput {
                focused: true,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 900.0),
                )),
                events,
                ..Default::default()
            },
            view,
        );
        let mut requests = Vec::new();
        let mut continuations = Vec::new();
        for command in rendered.commands {
            consume_settings_command(model, command, &mut requests, &mut continuations);
        }
        SettingsPaint {
            output: rendered.output,
            requests,
            continuations,
        }
    }

    /// Establish and paint a valid source-owned editor before Settings covers
    /// its logical navigation entry. Pushing Settings retires the live editor;
    /// only its bounded nonsecret restoration state belongs to navigation.
    fn covered_typed_surface_context(model: &mut LauncherViewModel, form: bool) -> egui::Context {
        use crikey_core::structured_arguments::{
            ArgumentField, ArgumentSchema, ExecutableKey, FieldId, FieldKind, OwnedItem,
        };
        use crikey_core::structured_view::{
            ActionMenuEntry, ActionSection, ExecutablePresentation, FormView, RouteId, RouteItemDefinition,
            StandardView, StructuredRouteOutcome, ViewDescriptor, ViewExecutionContext, ViewReply,
        };
        use crikey_core::{
            ArgumentPolicy, Category, ExecutionPolicy, Generation, HitPolicy, Item, ItemId, PluginId,
        };
        use std::num::NonZeroU64;

        let owner = PluginId("native.covered-settings".into());
        let target = OwnedItem {
            owner: owner.clone(),
            item: ItemId("covered-command".into()),
        };
        let executable = ExecutableKey {
            target: target.clone(),
            action: None,
        };
        let schema = Arc::new(ArgumentSchema {
            fields: vec![
                ArgumentField {
                    id: FieldId("covered-text".into()),
                    label: "Covered text".into(),
                    required: false,
                    placeholder: None,
                    validation_message: None,
                    kind: FieldKind::Text {
                        min_bytes: 0,
                        max_bytes: 128,
                        multiline: false,
                        default: Some("covered-root-value".into()),
                    },
                },
                ArgumentField {
                    id: FieldId("covered-password".into()),
                    label: "Covered password".into(),
                    required: false,
                    placeholder: None,
                    validation_message: None,
                    kind: FieldKind::Password {
                        min_bytes: 0,
                        max_bytes: 128,
                    },
                },
            ],
        });
        if form {
            let descriptor = Arc::new(ViewDescriptor {
                title: "Covered typed form".into(),
                definitions: vec![RouteItemDefinition {
                    item: Item {
                        stable_id: target.item.clone(),
                        plugin_id: owner.clone(),
                        category: Category::Application,
                        label: "Covered form submit".into(),
                        description: String::new(),
                        target: "route-local".into(),
                        search_terms: vec![],
                        icon_reference: None,
                        argument_policy: ArgumentPolicy::Forbidden,
                        hit_policy: HitPolicy::Ignored,
                        score_hint: 0,
                        metadata: Default::default(),
                        actions: vec![],
                    },
                    actionless_policy: Some(ExecutionPolicy::Plugin),
                    primary_action: None,
                    action_sections: vec![ActionSection {
                        id: "main".into(),
                        label: "Actions".into(),
                        entries: vec![ActionMenuEntry::Action(ExecutablePresentation {
                            action: None,
                            shortcut: None,
                            destructive: false,
                            schema: Some(schema),
                        })],
                    }],
                }]
                .into(),
                view: StandardView::Form(FormView { submit: executable }),
            });
            let request = model
                .open_standard_route(
                    owner.clone(),
                    7,
                    StructuredRouteOutcome::Push(RouteId("covered-form".into())),
                )
                .expect("admitted form route");
            assert!(model.publish_standard_view(
                owner,
                7,
                ViewReply {
                    context: ViewExecutionContext {
                        route: request.route,
                        session: request.session,
                        revision: NonZeroU64::new(11).unwrap(),
                    },
                    descriptor,
                }
            ));
        } else {
            let generation = Generation::from_raw(17);
            model.apply(UiCommand::SetQuery("covered typed command".into()));
            model.begin_generation(generation);
            model.set_root_presentation(generation, Vec::new(), Vec::new(), vec![target.clone()]);
            model.publish(
                generation,
                vec![crikey_ui::ResultRow {
                    target: crikey_ui::ActionTarget::Result {
                        owner: owner.clone(),
                        item: target.item.clone(),
                    },
                    source: Some(crikey_ui::ResultSource {
                        owner,
                        item: target.item.clone(),
                        kind: crikey_ui::ResultSourceKind::Ordinary,
                    }),
                    command_state: None,
                    label: "Covered typed command".into(),
                    description: String::new(),
                    deferred_preview: None,
                    icon_reference: None,
                    icon: None,
                    category: "command".into(),
                    plugin_name: "Covered typed fixture".into(),
                    highlights: Vec::new(),
                    argument_hint: None,
                    status: None,
                    default_action: None,
                    alternate_actions: Vec::new(),
                }],
                false,
            );
            assert!(model.open_inline_arguments(
                71,
                executable,
                schema,
                crikey_ui::PublicationIdentity::Suggestion {
                    generation,
                    producer: 7
                },
                None,
            ));
        }
        let input = model
            .inline_arguments()
            .expect("real model installed the typed editor");
        assert_eq!(input.view_context.is_some(), form);
        assert!(model.accepts_typed_input(input.revision, input.view, input.generation));
        let context = create_launcher_context();
        let visible = model.frame().expect("source-owned typed surface publication");
        let painted = build_launcher_frame(
            &context,
            egui::RawInput {
                focused: true,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 900.0),
                )),
                ..Default::default()
            },
            &visible,
        );
        assert!(
            painted.output.shapes.iter().any(|shape| matches!(
                &shape.shape, egui::epaint::Shape::Text(text) if text.galley.text() == "covered-root-value"
            )),
            "the covered editor must really have rendered before opening Settings"
        );
        let mut requests = Vec::new();
        let mut continuations = Vec::new();
        for command in painted.commands {
            consume_settings_command(model, command, &mut requests, &mut continuations);
        }
        assert!(requests.is_empty() && continuations.is_empty());
        context
    }

    #[test]
    fn unavailable_schema_retires_private_input_through_the_real_worker_and_renderer() {
        use crate::command_preferences::SettingsOperation;
        use crikey_app::CommandPreferencesStore;

        let directory = ConfigDir::new("schema-private-retirement");
        let environment = [
            "HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "CRIKEY_CONFIG_DIR",
            "CRIKEY_DATA_DIR",
            "CRIKEY_CACHE_DIR",
            "CRIKEY_STATE_DIR",
        ]
        .into_iter()
        .fold(DirectoryEnvironment::new(), |environment, variable| {
            environment.set(variable, directory.root.as_os_str())
        });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment)
            .expect("isolated settings directories");
        let root = directory.root.join("packages");
        let package = root.join("fixture");
        std::fs::create_dir_all(&package).unwrap();
        let manifest = concat!(
            include_str!("../../crikey-plugin-model/tests/data/spec-example.crikey.toml"),
            "\n[[configuration.field]]\nname = \"token\"\ntype = \"string\"\nsecret = true\n",
        );
        let manifest_path = package.join("crikey.toml");
        std::fs::write(&manifest_path, manifest).unwrap();
        let plugin = crikey_core::PluginId("native.dev.example.repositories".into());
        let key = format!("plugins.{}.settings.token", plugin.0);
        let (wake, wakes) = mpsc::channel();
        let mut worker = PreferenceWorker::spawn(
            Arc::new(Mutex::new(CommandPreferencesStore::empty())),
            Some(ConfigStore::load_with_policy(&directories, None).unwrap()),
            directories.clone(),
            Vec::new(),
            None,
            vec![(crikey_platform::PluginKind::Native, root)],
            move || {
                let _ = wake.send(());
            },
        )
        .expect("real configuration authority");
        let mut model = LauncherViewModel::new();
        model.activate();
        model.open_settings(Some(&key));
        let view = model.view().unwrap().0;
        let mut management = Management::new();
        management.search(view, SettingsOperation::BrowsePlugin { plugin }, &worker, None);
        receive(&mut management, &worker, view, &wakes);
        assert!(management
            .panel
            .fields
            .iter()
            .any(|field| field.key == key && field.secret));
        let schema = management.panel.schema;
        let context = create_launcher_context();
        let mut frame = model.frame().unwrap();
        paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
        paint(
            &context,
            &mut model,
            &management.panel,
            &mut frame,
            vec![egui::Event::Text("retired-private-canary".into())],
        );
        let filled = paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
        assert!(filled.output.shapes.iter().any(|shape| matches!(
            &shape.shape,
            egui::epaint::Shape::Text(text) if text.galley.text() == "••••••••"
        )));

        // Poll must revoke the private editor without waiting for another
        // settings request, even though the last schema revision is retained.
        std::fs::write(&manifest_path, "manifest-version = [").unwrap();
        worker.submit(crate::command_preferences::Request::Poll).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !management.panel.schema_rejected {
            while let Some(completion) = worker.take() {
                if completion.state != crate::command_preferences::CompletionState::Authoritative {
                    management.configuration_unavailable(
                        completion.state == crate::command_preferences::CompletionState::SchemaUnavailable,
                    );
                }
            }
            if !management.panel.schema_rejected {
                wakes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("schema rejection from the real configuration poll");
            }
        }
        paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
        // Refresh must also carry a typed refusal, not merely Unavailable.
        management.refresh(view, &worker);
        receive(&mut management, &worker, view, &wakes);
        assert_eq!(management.panel.schema, schema);
        assert!(management.panel.schema_rejected);
        assert!(!management.panel.authoritative);
        paint(&context, &mut model, &management.panel, &mut frame, Vec::new());

        std::fs::write(&manifest_path, manifest).unwrap();
        management.refresh(view, &worker);
        receive(&mut management, &worker, view, &wakes);
        assert!(!management.panel.schema_rejected);
        assert!(management.panel.authoritative);
        paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
        let enter = || egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let commands = paint(&context, &mut model, &management.panel, &mut frame, vec![enter()]);
        assert!(commands.requests.is_empty());
        // The real private field must save only the prefix before Enter, even
        // when a later edit arrives in the same renderer batch.
        let mut commands = paint(
            &context,
            &mut model,
            &management.panel,
            &mut frame,
            vec![
                egui::Event::Text("replacement-private-input".into()),
                enter(),
                egui::Event::Text("-after-save".into()),
            ],
        );
        let mut jobs = crikey_app::package_jobs::PackageJobs::new(
            directories,
            Vec::new(),
            None,
            worker.package_configuration(),
            Arc::new(|| {}),
        )
        .unwrap();
        let submitted = match commands.only_request() {
            crikey_ui::settings_management::Request::Edit {
                request_id, draft, ..
            } => {
                assert_eq!(draft, "replacement-private-input");
                *request_id
            }
            other => panic!("private Enter must produce an own-file edit, got {other:?}"),
        };
        commands.dispatch(&mut model, &mut management, view, &worker, &jobs);
        receive(&mut management, &worker, view, &wakes);
        assert_eq!(directory.store().get(&key), Some("replacement-private-input"));
        assert_eq!(management.panel.acknowledged, Some((key.clone(), submitted)));
        let saved = paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
        assert!(
            !saved.output.shapes.iter().any(|shape| matches!(
                &shape.shape,
                egui::epaint::Shape::Text(text) if text.galley.text() == "••••••••"
            )),
            "the correlated successful save must retire its private buffer"
        );
        jobs.shutdown().unwrap();
        worker.take_shutdown().unwrap().join().unwrap();
    }

    #[test]
    fn private_settings_paste_keeps_event_time_ownership_through_public_focus_and_real_saves() {
        use crate::command_preferences::{SettingsOperation, SettingsTarget};
        use crikey_app::CommandPreferencesStore;
        use crikey_ui::settings_management::Request;

        fn center(frame: &SettingsPaint, label: &str) -> egui::Pos2 {
            frame
                .output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::epaint::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("painted hit target missing: {label}"))
        }
        fn click(pos: egui::Pos2) -> Vec<egui::Event> {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        }
        fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
            egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }
        }
        fn safe(frame: &SettingsPaint, canary: &str, secret_key: &str) {
            assert!(!format!("{:?}", frame.output.shapes).contains(canary));
            for request in &frame.requests {
                match request {
                    Request::Search(text) => assert!(!text.contains(canary)),
                    Request::Edit { key, draft, .. } if key != secret_key => assert!(!draft.contains(canary)),
                    _ => (),
                }
            }
        }
        let command = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        for (form, search_destination) in [(false, true), (false, false), (true, true), (true, false)] {
            let directory = ConfigDir::new(match (form, search_destination) {
                (false, true) => "private-inline-to-search",
                (false, false) => "private-inline-to-public",
                (true, true) => "private-form-to-search",
                (true, false) => "private-form-to-public",
            });
            let environment = [
                "HOME",
                "APPDATA",
                "LOCALAPPDATA",
                "CRIKEY_CONFIG_DIR",
                "CRIKEY_DATA_DIR",
                "CRIKEY_CACHE_DIR",
                "CRIKEY_STATE_DIR",
            ]
            .into_iter()
            .fold(DirectoryEnvironment::new(), |environment, variable| {
                environment.set(variable, directory.root.as_os_str())
            });
            let directories =
                StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap();
            let root = directory.root.join("packages");
            let package = root.join("fixture");
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(
                package.join("crikey.toml"),
                concat!(
                    include_str!("../../crikey-plugin-model/tests/data/spec-example.crikey.toml"),
                    "\n[[configuration.field]]\nname = \"endpoint\"\ntype = \"string\"\n",
                    "\n[[configuration.field]]\nname = \"token\"\ntype = \"string\"\nsecret = true\n",
                ),
            )
            .unwrap();
            let plugin = crikey_core::PluginId("native.dev.example.repositories".into());
            let public_key = format!("plugins.{}.settings.endpoint", plugin.0);
            let secret_key = format!("plugins.{}.settings.token", plugin.0);
            let canary = "settings-private-paste-canary";
            let suffix = "publicsuffix";
            let (wake, wakes) = mpsc::channel();
            let mut worker = PreferenceWorker::spawn(
                Arc::new(Mutex::new(CommandPreferencesStore::empty())),
                Some(ConfigStore::load_with_policy(&directories, None).unwrap()),
                directories.clone(),
                Vec::new(),
                None,
                vec![(crikey_platform::PluginKind::Native, root)],
                move || {
                    let _ = wake.send(());
                },
            )
            .unwrap();
            let mut jobs = crikey_app::package_jobs::PackageJobs::new(
                directories,
                Vec::new(),
                None,
                worker.package_configuration(),
                Arc::new(|| {}),
            )
            .unwrap();
            let mut model = LauncherViewModel::new();
            model.activate();
            let context = covered_typed_surface_context(&mut model, form);
            let covered_view = model.inline_arguments().unwrap().view;
            model.open_settings(None);
            let view = model.view().unwrap().0;
            assert_ne!(view, covered_view);
            assert!(
                model.inline_arguments().is_none(),
                "Settings retires the live covered editor"
            );
            let mut management = Management::new();
            management.search(
                view,
                SettingsOperation::BrowsePlugin {
                    plugin: plugin.clone(),
                },
                &worker,
                None,
            );
            receive(&mut management, &worker, view, &wakes);
            // Give the earlier ordinary field a real persisted value so both
            // pointer targeting and Undo exercise its actual TextEdit.
            management.search(
                view,
                SettingsOperation::Edit {
                    key: public_key.clone(),
                    target: SettingsTarget::PluginUser {
                        plugin: plugin.clone(),
                    },
                    draft: "old-public-value".into(),
                },
                &worker,
                Some((management.panel.config, management.panel.schema)),
            );
            receive(&mut management, &worker, view, &wakes);
            assert!(
                management
                    .panel
                    .fields
                    .iter()
                    .position(|field| field.key == public_key)
                    .unwrap()
                    < management
                        .panel
                        .fields
                        .iter()
                        .position(|field| field.key == secret_key)
                        .unwrap()
            );
            let mut frame = model.frame().unwrap();
            assert!(frame.settings_open && frame.navigation.inline_arguments.is_none());
            paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
            let initial = paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
            let mask = center(&initial, "Enter secret");
            let destination = center(
                &initial,
                if search_destination {
                    "Search settings by name, description, or plugin"
                } else {
                    "old-public-value"
                },
            );
            paint(&context, &mut model, &management.panel, &mut frame, click(mask));
            let private_input =
                egui::Id::new(("managed-setting", Some(view.get()), secret_key.as_str(), true))
                    .with("private-input");
            assert_eq!(
                context.memory(|memory| memory.focused()),
                Some(private_input),
                "the actual painted mask must own the prefix"
            );
            let mut events = vec![egui::Event::Paste(canary.into())];
            events.extend(click(destination));
            events.push(key(egui::Key::A, command));
            events.push(egui::Event::Text(suffix.into()));
            let mut routed = paint(&context, &mut model, &management.panel, &mut frame, events);
            safe(&routed, canary, &secret_key);
            assert!(
                routed.output.shapes.iter().any(|shape| matches!(
                    &shape.shape, egui::epaint::Shape::Text(text) if text.galley.text() == suffix
                )),
                "only the destination's distinct suffix may paint publicly"
            );

            if search_destination {
                assert!(matches!(routed.only_request(), Request::Search(text) if text == suffix));
                routed.dispatch(&mut model, &mut management, view, &worker, &jobs);
                receive(&mut management, &worker, view, &wakes);
                // Filtering may legitimately retire the now-hidden private
                // draft; do not retain it merely to permit a later save.
                paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
                let mut undo = paint(
                    &context,
                    &mut model,
                    &management.panel,
                    &mut frame,
                    vec![key(egui::Key::Z, command)],
                );
                safe(&undo, canary, &secret_key);
                undo.dispatch(&mut model, &mut management, view, &worker, &jobs);
                receive(&mut management, &worker, view, &wakes);
                assert_eq!(directory.store().get(&secret_key), None);
            } else {
                let mut undo = paint(
                    &context,
                    &mut model,
                    &management.panel,
                    &mut frame,
                    vec![key(egui::Key::Z, command)],
                );
                safe(&undo, canary, &secret_key);
                undo.dispatch(&mut model, &mut management, view, &worker, &jobs);
                let restored = paint(
                    &context,
                    &mut model,
                    &management.panel,
                    &mut frame,
                    vec![key(egui::Key::A, command), egui::Event::Text(suffix.into())],
                );
                safe(&restored, canary, &secret_key);
                // Saving the still-live secret proves the prefix did not just
                // disappear. The ordinary field has its independent draft.
                let mask = center(&restored, "••••••••");
                paint(&context, &mut model, &management.panel, &mut frame, click(mask));
                let mut save = paint(
                    &context,
                    &mut model,
                    &management.panel,
                    &mut frame,
                    vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                );
                safe(&save, canary, &secret_key);
                assert!(matches!(save.only_request(), Request::Edit { key, draft, .. }
                    if key == &secret_key && draft == canary));
                save.dispatch(&mut model, &mut management, view, &worker, &jobs);
                receive(&mut management, &worker, view, &wakes);
                assert_eq!(directory.store().get(&secret_key), Some(canary));
                assert_eq!(directory.store().get(&public_key), Some("old-public-value"));
                let acknowledged = paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
                safe(&acknowledged, canary, &secret_key);
                // A real save changes configuration authority. Preserve the
                // ordinary draft's required explicit rebase, rather than
                // silently authorizing it under the newer revision.
                let rebase = center(&acknowledged, "Rebase draft");
                let rebased = paint(&context, &mut model, &management.panel, &mut frame, click(rebase));
                let public = center(&rebased, suffix);
                paint(&context, &mut model, &management.panel, &mut frame, click(public));
                let mut save = paint(
                    &context,
                    &mut model,
                    &management.panel,
                    &mut frame,
                    vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                );
                safe(&save, canary, &secret_key);
                assert!(matches!(save.only_request(), Request::Edit { key, draft, .. }
                    if key == &public_key && draft == suffix));
                save.dispatch(&mut model, &mut management, view, &worker, &jobs);
                receive(&mut management, &worker, view, &wakes);
                assert_eq!(directory.store().get(&secret_key), Some(canary));
                assert_eq!(directory.store().get(&public_key), Some(suffix));
            }
            jobs.shutdown().unwrap();
            worker.take_shutdown().unwrap().join().unwrap();
        }
    }

    #[test]
    fn settings_tab_suffix_and_private_save_receipts_follow_the_actual_focus_owner() {
        use crate::command_preferences::SettingsOperation;
        use crikey_app::CommandPreferencesStore;
        use crikey_ui::settings_management::Request;

        fn center(frame: &SettingsPaint, label: &str) -> egui::Pos2 {
            frame
                .output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::epaint::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing real field/control: {label}"))
        }
        fn click(pos: egui::Pos2) -> Vec<egui::Event> {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        }
        fn key(key: egui::Key, shift: bool) -> egui::Event {
            egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    shift,
                    ..Default::default()
                },
            }
        }
        fn deliver(
            context: &egui::Context,
            model: &mut LauncherViewModel,
            panel: &crikey_ui::settings_management::Panel,
            frame: &mut crikey_ui::ViewModel,
            events: Vec<egui::Event>,
        ) -> SettingsPaint {
            let mut rendered = paint(context, model, panel, frame, events);
            let mut requests = std::mem::take(&mut rendered.requests);
            let mut continuations = std::mem::take(&mut rendered.continuations);
            // Drive the real receipt and egui focus-resolution turns without
            // replaying input. Effectful commits are acknowledged by dispatch.
            for _ in 0..3 {
                rendered = paint(context, model, panel, frame, Vec::new());
                requests.append(&mut rendered.requests);
                continuations.append(&mut rendered.continuations);
            }
            rendered.requests = requests;
            rendered.continuations = continuations;
            rendered
        }
        fn edit(rendered: &SettingsPaint, key: &str, value: &str) {
            assert!(
                matches!(rendered.only_request(), Request::Edit { key: actual, draft, .. }
                if actual == key && draft == value)
            );
        }

        for form in [false, true] {
            let directory = ConfigDir::new(if form {
                "form-tab-and-private-receipts"
            } else {
                "inline-tab-and-private-receipts"
            });
            let environment = [
                "HOME",
                "APPDATA",
                "LOCALAPPDATA",
                "CRIKEY_CONFIG_DIR",
                "CRIKEY_DATA_DIR",
                "CRIKEY_CACHE_DIR",
                "CRIKEY_STATE_DIR",
            ]
            .into_iter()
            .fold(DirectoryEnvironment::new(), |environment, variable| {
                environment.set(variable, directory.root.as_os_str())
            });
            let directories =
                StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap();
            let root = directory.root.join("packages");
            let package = root.join("fixture");
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(
                package.join("crikey.toml"),
                concat!(
                    include_str!("../../crikey-plugin-model/tests/data/spec-example.crikey.toml"),
                    "\n[[configuration.field]]\nname = \"token\"\ntype = \"string\"\nsecret = true\n",
                    "\n[[configuration.field]]\nname = \"endpoint\"\ntype = \"string\"\n",
                ),
            )
            .unwrap();
            let plugin = crikey_core::PluginId("native.dev.example.repositories".into());
            let secret_key = format!("plugins.{}.settings.token", plugin.0);
            let public_key = format!("plugins.{}.settings.endpoint", plugin.0);
            let (wake, wakes) = mpsc::channel();
            let mut worker = PreferenceWorker::spawn(
                Arc::new(Mutex::new(CommandPreferencesStore::empty())),
                Some(ConfigStore::load_with_policy(&directories, None).unwrap()),
                directories.clone(),
                Vec::new(),
                None,
                vec![(crikey_platform::PluginKind::Native, root)],
                move || {
                    let _ = wake.send(());
                },
            )
            .unwrap();
            let mut jobs = crikey_app::package_jobs::PackageJobs::new(
                directories,
                Vec::new(),
                None,
                worker.package_configuration(),
                Arc::new(|| {}),
            )
            .unwrap();
            let mut model = LauncherViewModel::new();
            model.activate();
            let context = covered_typed_surface_context(&mut model, form);
            let covered_view = model.inline_arguments().unwrap().view;
            model.open_settings(None);
            let view = model.view().unwrap().0;
            assert_ne!(view, covered_view);
            assert!(
                model.inline_arguments().is_none(),
                "Settings retires the live covered editor"
            );
            let mut management = Management::new();
            management.search(view, SettingsOperation::BrowsePlugin { plugin }, &worker, None);
            receive(&mut management, &worker, view, &wakes);
            let mut frame = model.frame().unwrap();
            assert!(frame.settings_open && frame.navigation.inline_arguments.is_none());
            let initial = paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
            let mask = center(&initial, "Enter secret");
            deliver(&context, &mut model, &management.panel, &mut frame, click(mask));
            let private = egui::Id::new(("managed-setting", Some(view.get()), secret_key.as_str(), true))
                .with("private-input");
            let public =
                egui::Id::new(("managed-setting", Some(view.get()), public_key.as_str(), false)).with("text");
            assert_eq!(context.memory(|memory| memory.focused()), Some(private));

            let forward = deliver(
                &context,
                &mut model,
                &management.panel,
                &mut frame,
                vec![
                    key(egui::Key::Tab, false),
                    egui::Event::Text("public-after-tab".into()),
                ],
            );
            assert_eq!(context.memory(|memory| memory.focused()), Some(public));
            center(&forward, "public-after-tab");
            assert!(
                forward.requests.is_empty() && forward.continuations.is_empty(),
                "Tab edits but does not save"
            );
            let mut save = deliver(
                &context,
                &mut model,
                &management.panel,
                &mut frame,
                vec![key(egui::Key::Enter, false)],
            );
            edit(&save, &public_key, "public-after-tab");
            assert_ne!(
                context.memory(|memory| memory.focused()),
                Some(public),
                "submission retires editing focus"
            );
            save.dispatch(&mut model, &mut management, view, &worker, &jobs);
            receive(&mut management, &worker, view, &wakes);
            let saved = paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
            assert_ne!(
                context.memory(|memory| memory.focused()),
                Some(public),
                "matching receipt cannot restore focus"
            );
            assert_eq!(directory.store().get(&public_key), Some("public-after-tab"));
            assert_eq!(directory.store().get(&secret_key), None);

            let target = center(&saved, "public-after-tab");
            deliver(&context, &mut model, &management.panel, &mut frame, click(target));
            let backward = deliver(
                &context,
                &mut model,
                &management.panel,
                &mut frame,
                vec![
                    key(egui::Key::Tab, true),
                    egui::Event::Text("private-after-tab".into()),
                ],
            );
            assert_eq!(context.memory(|memory| memory.focused()), Some(private));
            center(&backward, "••••••••");
            assert!(!format!("{:?}", backward.output.shapes).contains("private-after-tab"));
            assert!(
                backward.requests.is_empty() && backward.continuations.is_empty(),
                "Shift+Tab edits but does not save"
            );
            let mut save = deliver(
                &context,
                &mut model,
                &management.panel,
                &mut frame,
                vec![key(egui::Key::Enter, false)],
            );
            edit(&save, &secret_key, "private-after-tab");
            assert_ne!(
                context.memory(|memory| memory.focused()),
                Some(private),
                "private submission retires focus"
            );
            save.dispatch(&mut model, &mut management, view, &worker, &jobs);

            // Hold the real receipt in the worker mailbox while the user
            // deliberately refocuses and creates a newer private draft.
            let pending = deliver(
                &context,
                &mut model,
                &management.panel,
                &mut frame,
                vec![egui::Event::Text("ignored-without-refocus".into())],
            );
            let mask = center(&pending, "••••••••");
            assert!(
                pending.requests.is_empty() && pending.continuations.is_empty(),
                "unfocused text cannot submit"
            );
            deliver(&context, &mut model, &management.panel, &mut frame, click(mask));
            deliver(
                &context,
                &mut model,
                &management.panel,
                &mut frame,
                vec![egui::Event::Text("-newer".into())],
            );
            receive(&mut management, &worker, view, &wakes);
            let newer = paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
            assert_eq!(
                context.memory(|memory| memory.focused()),
                Some(private),
                "an older receipt must not retire the explicitly refocused newer draft"
            );
            assert_eq!(directory.store().get(&secret_key), Some("private-after-tab"));
            assert!(!format!("{:?}", newer.output.shapes).contains("private-after-tab"));
            let rebase = center(&newer, "Rebase draft");
            let rebased = deliver(&context, &mut model, &management.panel, &mut frame, click(rebase));
            assert!(
                rebased.requests.is_empty() && rebased.continuations.is_empty(),
                "rebase does not save"
            );
            let mask = center(&rebased, "••••••••");
            deliver(&context, &mut model, &management.panel, &mut frame, click(mask));
            let mut save = deliver(
                &context,
                &mut model,
                &management.panel,
                &mut frame,
                vec![key(egui::Key::Enter, false)],
            );
            edit(&save, &secret_key, "private-after-tab-newer");
            assert_ne!(context.memory(|memory| memory.focused()), Some(private));
            save.dispatch(&mut model, &mut management, view, &worker, &jobs);
            receive(&mut management, &worker, view, &wakes);
            let acknowledged = deliver(
                &context,
                &mut model,
                &management.panel,
                &mut frame,
                vec![egui::Event::Text("also-ignored-without-refocus".into())],
            );
            assert_ne!(context.memory(|memory| memory.focused()), Some(private));
            center(&acknowledged, "Enter secret");
            assert!(
                acknowledged.requests.is_empty() && acknowledged.continuations.is_empty(),
                "receipt retirement cannot restore submission"
            );
            assert_eq!(
                directory.store().get(&secret_key),
                Some("private-after-tab-newer")
            );
            assert_eq!(directory.store().get(&public_key), Some("public-after-tab"));
            model.apply(UiCommand::Cancel);
            assert!(
                !model.is_settings_open(),
                "Cancel closes Settings over the saved typed navigation entry"
            );
            jobs.shutdown().unwrap();
            worker.take_shutdown().unwrap().join().unwrap();
        }
    }

    #[test]
    fn same_revision_recovery_restores_editable_settings_and_retains_ordinary_drafts() {
        use crate::command_preferences::{CompletionState, Request, SettingsOperation};
        use crikey_app::CommandPreferencesStore;

        fn settle_authoritative_completion(worker: &PreferenceWorker, wakes: &mpsc::Receiver<()>) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(completion) = worker.take() {
                    assert_eq!(completion.state, CompletionState::Authoritative);
                    return;
                }
                wakes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("the preceding authority request must settle before changing its source");
            }
        }

        let directory = ConfigDir::new("same-revision-recovery");
        let environment = [
            "HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "CRIKEY_CONFIG_DIR",
            "CRIKEY_DATA_DIR",
            "CRIKEY_CACHE_DIR",
            "CRIKEY_STATE_DIR",
        ]
        .into_iter()
        .fold(DirectoryEnvironment::new(), |environment, variable| {
            environment.set(variable, directory.root.as_os_str())
        });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap();
        let source = directories.config_dir().join("config.toml");
        assert!(!source.exists());
        let initial = ConfigStore::load_with_policy(&directories, None).unwrap();
        let original_revision = initial.revision();
        let (wake, wakes) = mpsc::channel();
        let mut worker = PreferenceWorker::spawn(
            Arc::new(Mutex::new(CommandPreferencesStore::empty())),
            Some(initial),
            directories.clone(),
            Vec::new(),
            None,
            Vec::new(),
            move || {
                let _ = wake.send(());
            },
        )
        .unwrap();
        let mut jobs = crikey_app::package_jobs::PackageJobs::new(
            directories,
            Vec::new(),
            None,
            worker.package_configuration(),
            Arc::new(|| {}),
        )
        .unwrap();
        let mut model = LauncherViewModel::new();
        model.activate();
        model.open_settings(Some(KEY_MAX_RESULTS));
        let view = model.view().unwrap().0;
        let mut management = Management::new();
        // Startup and Search each publish a general completion. Settings
        // responses precede their general completion on a separate channel, so
        // merely draining the projection does not settle the earlier request.
        settle_authoritative_completion(&worker, &wakes);
        management.search(
            view,
            SettingsOperation::Search {
                text: "max-results".into(),
            },
            &worker,
            None,
        );
        settle_authoritative_completion(&worker, &wakes);
        receive(&mut management, &worker, view, &wakes);
        let config = management.panel.config;
        let schema = management.panel.schema;
        let refusal = management.panel.schema_refusal;
        let context = create_launcher_context();
        let mut frame = model.frame().unwrap();
        paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
        paint(
            &context,
            &mut model,
            &management.panel,
            &mut frame,
            vec![egui::Event::Text("37".into())],
        );

        // Go through the same completion consumer as the resident loop, not a
        // manually replaced panel or a forced refresh.
        for malformed in [true, false] {
            if malformed {
                std::fs::create_dir_all(source.parent().unwrap()).unwrap();
                std::fs::write(&source, "[launcher").unwrap();
            } else {
                std::fs::remove_file(&source).unwrap();
            }
            worker.submit(Request::Poll).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(completion) = worker.take() {
                    let authoritative = completion.state == CompletionState::Authoritative;
                    if !authoritative {
                        management.configuration_unavailable(
                            completion.state == CompletionState::SchemaUnavailable,
                        );
                    }
                    if let Some(store) = completion.config {
                        assert_eq!(store.revision(), original_revision);
                        management.configuration_loaded(false, authoritative, model.view(), &worker);
                    }
                    assert_eq!(authoritative, !malformed);
                    break;
                }
                wakes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
            }
            if malformed {
                assert!(!management.panel.authoritative);
                assert!(
                    !management.panel.schema_rejected,
                    "ordinary TOML failure is not schema retirement"
                );
                paint(&context, &mut model, &management.panel, &mut frame, Vec::new());
            } else {
                assert!(
                    management.panel.loading,
                    "same-revision recovery must request metadata"
                );
                receive(&mut management, &worker, view, &wakes);
            }
        }
        assert!(management.panel.authoritative);
        assert_eq!(management.panel.config, config);
        assert_eq!(management.panel.schema, schema);
        assert_eq!(management.panel.schema_refusal, refusal);
        let mut commands = paint(
            &context,
            &mut model,
            &management.panel,
            &mut frame,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(matches!(commands.only_request(),
            crikey_ui::settings_management::Request::Edit { draft, .. } if draft == "37"));
        commands.dispatch(&mut model, &mut management, view, &worker, &jobs);
        receive(&mut management, &worker, view, &wakes);
        assert_eq!(directory.store().get(KEY_MAX_RESULTS), Some("37"));
        assert!(management.panel.acknowledged.is_some());
        jobs.shutdown().unwrap();
        worker.take_shutdown().unwrap().join().unwrap();
    }

    #[test]
    fn indexed_install_preflight_failure_keeps_the_real_resident_owner_open() {
        use crikey_app::package_jobs::{JobOutcome, PackageJobs, ResidentPackageAccess};
        use crikey_app::CommandPreferencesStore;
        use crikey_ui::settings_management::{Request, RuntimeState, SourceKind};
        let directory = ConfigDir::new("indexed-install-preflight");
        let environment = [
            "HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "CRIKEY_CONFIG_DIR",
            "CRIKEY_DATA_DIR",
            "CRIKEY_CACHE_DIR",
            "CRIKEY_STATE_DIR",
        ]
        .into_iter()
        .fold(DirectoryEnvironment::new(), |environment, variable| {
            environment.set(variable, directory.root.as_os_str())
        });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap();
        let (wake, wakes) = mpsc::channel();
        let mut worker = PreferenceWorker::spawn(
            Arc::new(Mutex::new(CommandPreferencesStore::empty())),
            Some(ConfigStore::load_with_policy(&directories, None).unwrap()),
            directories.clone(),
            Vec::new(),
            None,
            Vec::new(),
            {
                let wake = wake.clone();
                move || {
                    let _ = wake.send(());
                }
            },
        )
        .unwrap();
        let (owner, requests) = ResidentOwner::new(Vec::new(), Arc::new(|| {}));
        let access = ResidentPackageAccess::new(
            Arc::new(crikey_package_manager::LauncherLock::acquire(&directories).unwrap()),
            owner.clone(),
        );
        let mut jobs = PackageJobs::new(
            directories,
            Vec::new(),
            Some(access),
            worker.package_configuration(),
            Arc::new(move || {
                let _ = wake.send(());
            }),
        )
        .unwrap();
        let mut model = LauncherViewModel::new();
        model.activate();
        model.open_settings(None);
        let view = model.view().unwrap().0;
        let mut management = Management::new();
        management.request(
            Request::InstallFrom {
                source: "fixture".into(),
                kind: SourceKind::Index,
            },
            view,
            &worker,
            Some(&jobs),
        );
        let backend = *management.ids.values().next().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            management.observe_runtime_state(owner.gate.state());
            management.drain(model.view(), &worker, Some(&jobs));
            if management.panel.jobs.iter().any(|job| job.terminal) {
                break;
            }
            wakes
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
        }
        assert!(matches!(
            jobs.snapshot(backend).unwrap().outcome,
            Some(JobOutcome::Failed {
                restart_required: false,
                reconciliation: None,
                ..
            })
        ));
        assert!(matches!(owner.gate.state(), PluginAdmission::Open));
        assert!(
            matches!(requests.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "no owner quiescence request may be made before indexed preflight succeeds"
        );
        assert_eq!(management.panel.runtime_state, RuntimeState::Open);
        assert_eq!(&*management.panel.notice, "Operation failed; see job details");
        assert!(management
            .panel
            .jobs
            .iter()
            .any(|job| job.status.contains("index")));
        jobs.shutdown().unwrap();
        worker.take_shutdown().unwrap().join().unwrap();
    }

    #[test]
    fn accepted_setting_edit_receipt_survives_metadata_navigation_and_view_replacement() {
        use crate::command_preferences::PreferenceWorker;
        use crikey_app::package_jobs::PackageJobs;
        use crikey_app::CommandPreferencesStore;
        use crikey_ui::settings_management::{Category, Request};
        use std::time::{Duration, Instant};

        fn receive(
            management: &mut Management,
            worker: &PreferenceWorker,
            view: crikey_ui::ViewId,
            wakes: &mpsc::Receiver<()>,
        ) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                while worker.take().is_some() {}
                management.drain(Some((view, crikey_ui::ViewKind::Settings)), worker, None);
                if !management.panel.loading {
                    return;
                }
                wakes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("accepted settings request must complete");
            }
        }

        let directory = ConfigDir::new("edit-receipt-navigation");
        let environment = [
            "HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "CRIKEY_CONFIG_DIR",
            "CRIKEY_DATA_DIR",
            "CRIKEY_CACHE_DIR",
            "CRIKEY_STATE_DIR",
        ]
        .into_iter()
        .fold(DirectoryEnvironment::new(), |environment, variable| {
            environment.set(variable, directory.root.as_os_str())
        });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment)
            .expect("isolated settings directories");
        let (wake, wakes) = mpsc::channel();
        let mut worker = PreferenceWorker::spawn(
            Arc::new(Mutex::new(CommandPreferencesStore::empty())),
            Some(directory.store()),
            directories.clone(),
            Vec::new(),
            None,
            Vec::new(),
            move || {
                let _ = wake.send(());
            },
        )
        .expect("real configuration worker");
        let mut jobs = PackageJobs::new(
            directories,
            Vec::new(),
            None,
            worker.package_configuration(),
            Arc::new(|| {}),
        )
        .expect("real package service");
        let mut model = LauncherViewModel::new();
        model.activate();
        model.open_settings(None);
        let view = model.view().unwrap().0;
        let mut management = Management::new();
        management.request(Request::Search(String::new()), view, &worker, Some(&jobs));
        receive(&mut management, &worker, view, &wakes);

        let edit = |management: &Management, request_id, draft: &str| Request::Edit {
            request_id,
            key: KEY_MAX_RESULTS.into(),
            plugin: None,
            draft: draft.into(),
            config: management.panel.config,
            schema: management.panel.schema,
        };
        for (request_id, value, navigation) in [
            (801, "17", Request::Search("max-results".into())),
            (802, "18", Request::Category(Category::Launcher)),
        ] {
            management.request(edit(&management, request_id, value), view, &worker, Some(&jobs));
            let accepted = management.panel.request;
            management.request(navigation, view, &worker, Some(&jobs));
            management.request(Request::Search("appearance".into()), view, &worker, Some(&jobs));
            management.request(Request::Search("max-results".into()), view, &worker, Some(&jobs));
            assert_eq!(
                management.panel.request, accepted,
                "metadata cannot retire an accepted save"
            );
            receive(&mut management, &worker, view, &wakes);
            assert_eq!(directory.store().get(KEY_MAX_RESULTS), Some(value));
            assert_eq!(
                management.panel.acknowledged,
                Some((KEY_MAX_RESULTS.into(), request_id))
            );
            assert!(management.panel.edit_notice.starts_with("Saved."));
            assert!(management
                .panel
                .fields
                .iter()
                .any(|field| { field.key == KEY_MAX_RESULTS && field.value == value }));
            assert_eq!(management.panel.projection_config, management.panel.config);
        }

        management.request(edit(&management, 803, "invalid"), view, &worker, Some(&jobs));
        management.request(Request::Search("max-results".into()), view, &worker, Some(&jobs));
        receive(&mut management, &worker, view, &wakes);
        assert!(management.panel.edit_notice.starts_with("Edit rejected"));
        assert_eq!(directory.store().get(KEY_MAX_RESULTS), Some("18"));
        assert_eq!(management.panel.acknowledged, Some((KEY_MAX_RESULTS.into(), 802)));

        management.request(edit(&management, 804, "19"), view, &worker, Some(&jobs));
        management.request(Request::Search("appearance".into()), view, &worker, Some(&jobs));
        model.close_settings();
        management.drain(None, &worker, None);
        assert!(!management.panel.loading);
        assert!(management.edit.is_none());
        assert!(management.pending_search.is_none());
        model.open_settings(None);
        let replacement = model.view().unwrap().0;
        assert_ne!(view, replacement);
        management.request(
            Request::Search("max-results".into()),
            replacement,
            &worker,
            Some(&jobs),
        );
        receive(&mut management, &worker, replacement, &wakes);
        assert_eq!(directory.store().get(KEY_MAX_RESULTS), Some("19"));
        assert_eq!(management.panel.view, Some(replacement));
        assert_eq!(
            management.panel.acknowledged,
            Some((KEY_MAX_RESULTS.into(), 802)),
            "a retired view's receipt cannot acknowledge replacement input"
        );
        assert!(management
            .panel
            .fields
            .iter()
            .any(|field| { field.key == KEY_MAX_RESULTS && field.value == "19" }));
        jobs.shutdown().expect("package service shutdown");
        worker
            .take_shutdown()
            .unwrap()
            .join()
            .expect("configuration worker shutdown");
    }

    /// A private configuration directory, removed on drop, so a test writes a
    /// real `config.toml` through the real store rather than through a stub.
    struct ConfigDir {
        root: std::path::PathBuf,
    }

    impl ConfigDir {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "crikey-settings-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("a temporary directory can be created");
            Self { root }
        }

        fn store(&self) -> ConfigStore {
            ConfigStore::load_with_policy(&self.directories(), None).expect("an empty tree loads")
        }

        fn directories(&self) -> StandardDirectories {
            // Every variable any convention consults, pinned to one scratch
            // directory: the Windows base is resolved from `APPDATA` and
            // `LOCALAPPDATA` before the `CRIKEY_*_DIR` overrides are applied,
            // so a fixture that pins only the overrides fails on Windows with
            // a missing variable rather than testing anything about settings.
            let environment = [
                "HOME",
                "APPDATA",
                "LOCALAPPDATA",
                "CRIKEY_CONFIG_DIR",
                "CRIKEY_DATA_DIR",
                "CRIKEY_CACHE_DIR",
                "CRIKEY_STATE_DIR",
            ]
            .into_iter()
            .fold(DirectoryEnvironment::new(), |environment, variable| {
                environment.set(variable, self.root.as_os_str())
            });
            // The host's own convention, not a fixed one: `temp_dir()` answers
            // `C:\...` on Windows, which the XDG rule rightly refuses as not
            // absolute, and the fixture would fail for a reason that has
            // nothing to do with settings.
            StandardDirectories::resolve(DirectoryConvention::current(), &environment)
                .expect("every directory is pinned by an override")
        }
    }

    impl Drop for ConfigDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn terminal_appearance_and_navigation_edits_reject_full_candidate_without_writes() {
        let directory = ConfigDir::new("appearance-navigation-validation");
        let mut store = directory.store();
        persist(&mut store, crikey_config::KEY_THEME, "dark").unwrap();
        let before = std::fs::read(store.config_path()).unwrap();
        let revision = store.revision();
        for (key, value, reason) in [
            (
                crikey_config::KEY_THEME_OVERRIDES,
                r##"{"canvas":"#111111","text":"#111111"}"##,
                "contrast",
            ),
            (
                crikey_config::KEY_NAVIGATION_BINDINGS,
                r#"{"next":["Ctrl+Alt+J"],"previous":["Ctrl+Alt+J"]}"#,
                "overlap",
            ),
            (KEY_ACTIVATION_HOTKEY, "Down", "navigation"),
        ] {
            let error = persist(&mut store, key, value).unwrap_err();
            assert!(error.to_lowercase().contains(reason), "{error}");
            assert_eq!(std::fs::read(store.config_path()).unwrap(), before);
            assert_eq!(store.revision(), revision);
        }
    }

    #[test]
    fn unreadable_startup_configuration_preserves_durable_recall_until_authoritative_opt_in() {
        use crikey_app::{QueryHistoryMode, QueryHistoryStore};
        use std::{fs, time::Duration};

        for failure in ["malformed", "unreadable", "invalid-mode"] {
            let home = ConfigDir::new(failure);
            let directories = home.directories();
            let config = home.root.join("config.toml");
            let path = home.root.join("query-history.json");
            let expiry = Duration::from_secs(600);
            fs::write(&config, "[launcher]\nquery-history = \"persistent\"\n").unwrap();
            let loaded = ConfigStore::load_with_policy(&directories, None).unwrap();
            let mut model = LauncherViewModel::new();
            {
                let mut history = QueryHistoryStore::new(&path, expiry);
                apply_navigation_preferences(Some(&loaded), &mut model, &mut history);
                assert_eq!(history.mode(), QueryHistoryMode::Persistent);
                history.record_submitted("durable private query").unwrap();
            }
            let saved = fs::read(&path).unwrap();
            if failure == "malformed" {
                fs::write(&config, "[launcher\n").unwrap();
            } else if failure == "invalid-mode" {
                fs::write(&config, "[launcher]\nquery-history = \"persisent\"\n").unwrap();
            } else {
                // A directory cannot be read as a config file even under root;
                // chmod-based unreadability would not be a portable regression.
                fs::remove_file(&config).unwrap();
                fs::create_dir(&config).unwrap();
            }
            let failed = ConfigStore::load_with_policy(&directories, None).ok();
            assert_eq!(failed.is_some(), failure == "invalid-mode");
            let mut history = QueryHistoryStore::new(&path, expiry);
            {
                apply_navigation_preferences(failed.as_ref(), &mut model, &mut history);
                assert_eq!(history.mode(), QueryHistoryMode::Session);
                assert!(
                    history.snapshot().is_empty(),
                    "failed load grants no durable read"
                );
                history.record_submitted("provisional private query").unwrap();
                assert_eq!(history.snapshot(), ["provisional private query"]);
                assert_eq!(fs::read(&path).unwrap(), saved);
            }
            assert_eq!(fs::read(&path).unwrap(), saved);
            if failure == "unreadable" {
                fs::remove_dir(&config).unwrap();
            }
            fs::write(&config, "[launcher]\nquery-history = \"persistent\"\n").unwrap();
            let recovered = ConfigStore::load_with_policy(&directories, None).unwrap();
            apply_navigation_preferences(Some(&recovered), &mut model, &mut history);
            assert_eq!(
                history.snapshot(),
                ["provisional private query", "durable private query"]
            );
            drop(history);
            let mut restarted = QueryHistoryStore::new(&path, expiry);
            apply_navigation_preferences(Some(&recovered), &mut model, &mut restarted);
            assert_eq!(
                restarted.snapshot(),
                ["provisional private query", "durable private query"]
            );
            let saved = fs::read(&path).unwrap();
            fs::write(&config, "[launcher]\nquery-history = \"persisent\"\n").unwrap();
            let invalid = ConfigStore::load_with_policy(&directories, None).unwrap();
            apply_navigation_preferences(Some(&invalid), &mut model, &mut restarted);
            assert_eq!(restarted.mode(), QueryHistoryMode::Persistent);
            assert_eq!(
                restarted.snapshot(),
                ["provisional private query", "durable private query"]
            );
            drop(restarted);
            assert_eq!(
                fs::read(&path).unwrap(),
                saved,
                "invalid reload retains last-good behavior"
            );
        }
    }

    #[test]
    fn terminal_invalid_chord_diagnostics_never_include_unknown_or_trailing_components() {
        let directory = ConfigDir::new("navigation-redacted-diagnostics");
        let mut store = directory.store();
        persist(&mut store, crikey_config::KEY_THEME, "dark").unwrap();
        let before = std::fs::read(store.config_path()).unwrap();
        for chord in ["Ctrl+PRIVATE_CHORD_CANARY", "Ctrl+J+PRIVATE_CHORD_CANARY"] {
            let draft = format!(r#"{{"next":["{chord}"]}}"#);
            let error = persist(&mut store, crikey_config::KEY_NAVIGATION_BINDINGS, &draft).unwrap_err();
            assert!(error.contains("known"), "{error}");
            assert!(!error.contains("PRIVATE_CHORD_CANARY"), "{error}");
            assert_eq!(std::fs::read(store.config_path()).unwrap(), before);
        }
    }

    #[test]
    fn authoritative_disabled_history_and_explicit_clear_remove_saved_recall() {
        use crikey_app::{QueryHistoryMode, QueryHistoryStore};
        use std::{fs, time::Duration};

        for mode in ["session", "off", "default", "clear"] {
            let home = ConfigDir::new(mode);
            let config = home.root.join("config.toml");
            let path = home.root.join("query-history.json");
            let expiry = Duration::from_secs(600);
            {
                let mut history = QueryHistoryStore::new(&path, expiry);
                history.set_mode(QueryHistoryMode::Persistent).unwrap();
                history.record_submitted("saved private query").unwrap();
            }
            let text = if mode == "default" {
                String::new()
            } else {
                format!(
                    "[launcher]\nquery-history = \"{}\"\n",
                    if mode == "clear" { "persistent" } else { mode }
                )
            };
            fs::write(&config, text).unwrap();
            let loaded = ConfigStore::load_with_policy(&home.directories(), None).unwrap();
            let mut model = LauncherViewModel::new();
            {
                let mut history = QueryHistoryStore::new(&path, expiry);
                apply_navigation_preferences(Some(&loaded), &mut model, &mut history);
                if mode == "clear" {
                    assert_eq!(history.snapshot(), ["saved private query"]);
                    history.clear().unwrap();
                }
                assert!(history.snapshot().is_empty());
                assert!(!path.exists());
                if mode == "off" {
                    assert!(!history.record_submitted("ignored").unwrap());
                }
            }
            assert!(!path.exists(), "shutdown must not recreate cleared history");
        }
    }

    #[test]
    fn a_dismiss_hides_the_launcher_and_a_later_activation_shows_it_again() {
        // The defect this closes: dismissing used to end the process whenever
        // the hotkey had not registered, so the owner's only route back to the
        // launcher was a terminal.
        let mut view_model = LauncherViewModel::new();
        view_model.activate();
        let effect = view_model
            .apply(UiCommand::Cancel)
            .expect("cancelling a launcher with an empty query dismisses it");
        assert_eq!(effect, UiEffect::Dismissed);
        assert_eq!(residency(&effect), Some(Residency::Hide));

        view_model.activate();
        assert!(
            view_model.is_visible(),
            "the process survived the dismiss, so the same launcher can be raised again"
        );
    }

    #[test]
    fn only_a_quit_ends_the_process() {
        assert_eq!(residency(&UiEffect::Quit), Some(Residency::Exit));
        assert_eq!(residency(&UiEffect::Query("x".to_owned())), None);
        assert_eq!(
            residency(&UiEffect::SetSetting {
                request_id: crikey_ui::next_setting_edit_id(),
                key: KEY_MAX_RESULTS.to_owned(),
                value: "5".to_owned(),
            }),
            None
        );
    }

    #[test]
    fn a_refused_hotkey_leaves_the_launcher_running_and_opens_the_row_that_fixes_it() {
        let mut view_model = LauncherViewModel::new();
        let diagnostic = surface_hotkey_failure(&mut view_model, "Ctrl+Alt+Space", "already owned");
        assert!(diagnostic.contains("Ctrl+Alt+Space"), "{diagnostic}");
        assert!(diagnostic.contains("already owned"), "{diagnostic}");
        assert!(diagnostic.contains("stays running"), "{diagnostic}");

        view_model.activate();
        let frame = view_model.frame().expect("the launcher comes up visible");
        assert!(frame.settings_open, "the user needs somewhere to fix it");
        assert_eq!(frame.settings_focus.as_deref(), Some(KEY_ACTIVATION_HOTKEY));

        // And it is still resident: an Escape hides rather than exits.
        assert_eq!(residency(&UiEffect::Dismissed), Some(Residency::Hide));
    }

    #[test]
    fn setting_the_activation_hotkey_persists_to_the_user_global_layer() {
        let directory = ConfigDir::new("hotkey-set");
        let mut store = directory.store();
        let report = persist(&mut store, KEY_ACTIVATION_HOTKEY, "Ctrl+Shift+P").unwrap();
        assert_eq!(report, "launcher.activation-hotkey = Ctrl+Shift+P");
        let reloaded = directory.store();
        assert_eq!(reloaded.get(KEY_ACTIVATION_HOTKEY), Some("Ctrl+Shift+P"));
        assert_eq!(
            reloaded.layer_of(KEY_ACTIVATION_HOTKEY),
            Some(ConfigLayer::UserGlobal)
        );
    }

    #[test]
    fn an_unparseable_accelerator_never_reaches_the_configuration_file() {
        let directory = ConfigDir::new("hotkey-garbage");
        let mut store = directory.store();

        let report = persist(&mut store, KEY_ACTIVATION_HOTKEY, "Ctrl+").unwrap_err();

        assert!(report.contains("not a valid accelerator"), "{report}");
        let reloaded = directory.store();
        assert_eq!(
            reloaded.get(KEY_ACTIVATION_HOTKEY),
            Some("Ctrl+Alt+Space"),
            "the refused edit left the built-in default in place"
        );
    }

    #[test]
    fn a_setting_a_higher_layer_outranks_is_saved_and_reported_as_outranked() {
        let directory = ConfigDir::new("outranked");
        std::fs::write(
            directory.root.join("config.toml"),
            "[launcher]\nprofile = \"work\"\n",
        )
        .expect("the user file can be written");
        std::fs::create_dir_all(directory.root.join("profiles")).expect("profiles directory");
        std::fs::write(
            directory.root.join("profiles").join("work.toml"),
            "[launcher]\nactivation-hotkey = \"Ctrl+Alt+K\"\n",
        )
        .expect("the profile can be written");
        let mut store = directory.store();

        let report = persist(&mut store, KEY_ACTIVATION_HOTKEY, "Ctrl+Shift+P").unwrap();

        assert!(report.contains("still supplies Ctrl+Alt+K"), "{report}");
        assert_eq!(
            configured_hotkey(Some(&store)),
            "Ctrl+Alt+K",
            "registration consumes the complete effective state, not the submitted draft"
        );
    }

    /// The hint line's setting has to survive the whole way round: the panel
    /// offers it, a write lands in the layer `crikey config` reports, and the
    /// panel then reads back what was written. A key the renderer honours but
    /// the surface never lists is a setting only someone who read the source
    /// could find.
    #[test]
    fn the_hint_line_setting_round_trips_through_the_settings_rows() {
        let directory = ConfigDir::new("show-hints");
        let mut store = directory.store();

        let default = rows(Some(&store))
            .into_iter()
            .find(|row| row.key == KEY_SHOW_HINTS)
            .expect("the panel offers the hint line");
        assert_eq!(default.label, "Show keyboard hints");
        assert_eq!(default.value, "true", "an unconfigured launcher shows its hints");
        assert_eq!(default.source, ConfigLayer::BuiltInDefaults.as_str());
        assert!(configured_show_hints(Some(&store)));

        let report = persist(&mut store, KEY_SHOW_HINTS, "false").expect("the key is a setting");
        assert_eq!(report, "launcher.show-hints = false");

        let reloaded = directory.store();
        let saved = rows(Some(&reloaded))
            .into_iter()
            .find(|row| row.key == KEY_SHOW_HINTS)
            .expect("the panel still offers the hint line");
        assert_eq!(saved.value, "false");
        assert_eq!(saved.source, ConfigLayer::UserGlobal.as_str());
        assert!(
            !configured_show_hints(Some(&reloaded)),
            "the launcher reads back the choice the panel wrote"
        );
    }

    /// The renderer takes this as a plain boolean, so a value it cannot read is
    /// refused on the way in rather than silently treated as "off" -- a user who
    /// typed `yes` would otherwise be looking at a hidden hint line and a
    /// configuration file that says they asked for something else.
    #[test]
    fn a_hint_line_value_that_is_not_a_boolean_is_refused_before_it_is_written() {
        for accepted in ["true", "false"] {
            assert!(
                validate(KEY_SHOW_HINTS, accepted).is_ok(),
                "{accepted} is one of the two values the renderer honours"
            );
        }

        for refused in ["yes", "no", "1", "0", "True", "off"] {
            let error = validate(KEY_SHOW_HINTS, refused).expect_err("only `true` and `false` are honoured");
            assert!(error.contains("must be `true` or `false`"), "{error}");
            assert!(error.contains(refused), "the message names the value: {error}");
        }

        let directory = ConfigDir::new("show-hints-refused");
        let mut store = directory.store();
        assert!(persist(&mut store, KEY_SHOW_HINTS, "yes").is_err());
        assert!(
            configured_show_hints(Some(&directory.store())),
            "a refused edit leaves the launcher showing what it showed before"
        );
    }

    /// The corner setting has to survive the whole way round for the same
    /// reason the hint line does: the panel offers it, the write lands in the
    /// layer `crikey config` reports, and the panel reads back what was
    /// written. A key the renderer honours but the surface never lists is a
    /// setting only someone who read the source could find.
    #[test]
    fn the_rounded_corner_setting_round_trips_through_the_settings_rows() {
        let directory = ConfigDir::new("rounded-corners");
        let mut store = directory.store();

        let default = rows(Some(&store))
            .into_iter()
            .find(|row| row.key == KEY_ROUNDED_CORNERS)
            .expect("the panel offers the window's corners");
        assert_eq!(default.label, "Rounded corners");
        assert_eq!(
            default.value, "true",
            "an unconfigured launcher rounds its corners"
        );
        assert_eq!(default.source, ConfigLayer::BuiltInDefaults.as_str());
        assert!(configured_rounded_corners(Some(&store)));

        let report = persist(&mut store, KEY_ROUNDED_CORNERS, "false").expect("the key is a setting");
        assert_eq!(report, "launcher.rounded-corners = false");

        let reloaded = directory.store();
        let saved = rows(Some(&reloaded))
            .into_iter()
            .find(|row| row.key == KEY_ROUNDED_CORNERS)
            .expect("the panel still offers the window's corners");
        assert_eq!(saved.value, "false");
        assert_eq!(saved.source, ConfigLayer::UserGlobal.as_str());
        assert!(
            !configured_rounded_corners(Some(&reloaded)),
            "the launcher reads back the choice the panel wrote"
        );
    }

    /// The window shape is a plain boolean, so a value the renderer cannot read
    /// is refused on the way in rather than silently squaring the corners off:
    /// the shape of the window is the only report of this setting, so a user who
    /// typed `yes` would have nothing on screen naming the value at fault.
    #[test]
    fn a_rounded_corner_value_that_is_not_a_boolean_is_refused_before_it_is_written() {
        for accepted in ["true", "false"] {
            assert!(
                validate(KEY_ROUNDED_CORNERS, accepted).is_ok(),
                "{accepted} is one of the two values the renderer honours"
            );
        }

        for refused in ["yes", "no", "1", "0", "True", "off"] {
            let error =
                validate(KEY_ROUNDED_CORNERS, refused).expect_err("only `true` and `false` are honoured");
            assert!(error.contains("must be `true` or `false`"), "{error}");
            assert!(error.contains(refused), "the message names the value: {error}");
        }

        let directory = ConfigDir::new("rounded-corners-refused");
        let mut store = directory.store();
        assert!(persist(&mut store, KEY_ROUNDED_CORNERS, "yes").is_err());
        assert!(
            configured_rounded_corners(Some(&directory.store())),
            "a refused edit leaves the window the shape it already had"
        );
    }

    /// A hand-edited configuration file is the one place an unrecognised value
    /// can reach the reader, because [`validate`] never saw it. Only the exact
    /// text `false` may square the corners off: any other text is a typo, and
    /// changing the shape of the window over one would leave the user with no
    /// way to tell a rejected edit from an applied one.
    #[test]
    fn only_the_exact_text_false_squares_the_launchers_corners_off() {
        let directory = ConfigDir::new("rounded-corners-lenient");

        assert!(
            configured_rounded_corners(None),
            "a launch whose configuration would not load still draws a window"
        );

        let mut store = directory.store();
        assert!(persist(&mut store, KEY_ROUNDED_CORNERS, "false").is_ok());
        assert!(!configured_rounded_corners(Some(&directory.store())));

        for typo in ["False", "FALSE", "no", "0", "off", " false"] {
            let mut store = directory.store();
            store.set_user_global(KEY_ROUNDED_CORNERS, typo);
            assert!(
                configured_rounded_corners(Some(&store)),
                "`{typo}` is not `false`, so the corners stay round"
            );
        }
    }

    /// The command line and the panel must be one settings surface, not two:
    /// a value written here is the value the panel then shows, and an unknown
    /// key is refused rather than stored where nothing will ever read it.
    #[test]
    fn a_command_line_write_lands_in_the_same_layer_the_panel_writes() {
        let directory = ConfigDir::new("cli-write");
        let mut store = directory.store();

        let report = persist(&mut store, KEY_ACTIVATION_HOTKEY, "Ctrl+Alt+K").expect("the key is a setting");
        assert_eq!(report, "launcher.activation-hotkey = Ctrl+Alt+K");
        assert_eq!(
            store.layer_of(KEY_ACTIVATION_HOTKEY),
            Some(ConfigLayer::UserGlobal)
        );

        let reloaded = directory.store();
        let row = rows(Some(&reloaded))
            .into_iter()
            .find(|row| row.key == KEY_ACTIVATION_HOTKEY)
            .expect("the panel offers the hotkey");
        assert_eq!(
            row.value, "Ctrl+Alt+K",
            "the panel reads back what the command line wrote"
        );
        assert_eq!(row.source, ConfigLayer::UserGlobal.as_str());

        let refused = persist(&mut store, "launcher.nope", "x").expect_err("an unknown key is not a setting");
        assert!(refused.contains("is not a launcher setting"), "{refused}");
    }
}
