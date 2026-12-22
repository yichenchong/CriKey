//! The implementation behind CriKey's two executables (spec 28).
//!
//! `crikey` is the console command line and `crikey-launcher` is the graphical
//! entry point; both are thin `main` functions over [`cli_main`] and
//! [`start_launcher`] here, so the launcher has exactly one composition root
//! whichever binary started it. See `src/bin/crikey-launcher.rs` for why two
//! binaries rather than one.

mod activation_commands;
mod calculator;
mod catalog_commands;
mod command_history;
mod command_preferences;
mod config_commands;
mod dev_commands;
mod file_provider;
mod legacy_commands;
mod modern_commands;
mod native_commands;
mod package_commands;
mod plugin_commands;
mod settings;
#[cfg(target_os = "linux")]
mod web_host;

use calculator::Calculator;
use crikey_app::{
    admitted_plugin_roots, ActionEffect, ActionSubmission, AliasTable, App, BatchState,
    DefaultCatalogFetcher, DisabledPlugins, LegacyDriver, LegacyProvider, ModernDriver, ModernProvider,
    NativeDriver, NativeProvider, PipelineConfig, PluginActionRouter, ProviderQueryContext, QueryPipeline,
    RemoteCatalogService, RemoteSource, ResultBatch, SearchService, SelectionHistoryStore, StartupJournal,
    StartupMode, StartupStage,
};
use crikey_benchmarks::{
    run_catalog_benchmark, BenchmarkConfig, BenchmarkReport, PrefixLatency, STRESS_CATALOG_SIZE,
};
use crikey_catalog::{CatalogCache, FileCatalogCache};
use crikey_config::{
    administrator_policy_path, ConfigStore, ConfigurationPublisher, KEY_COALESCE_MS, KEY_MAXIMUM_WAIT_MS,
    KEY_MAX_RESULTS, KEY_RELOAD_INTERVAL_MS,
};
#[cfg(target_os = "linux")]
use crikey_core::WebStorage;
use crikey_core::{Generation, Item, PageWebSurface, PluginId};
use crikey_input_scheduler::{
    ActivationPolicy, DebouncePolicy, PluginPolicy, QueuePolicy, SchedulingProfile,
};
use crikey_legacy_compat::LegacyDeadlines;
use crikey_package_manager::LauncherLock;
use crikey_platform::{DirectoryConvention, PluginKind, StandardDirectories};
use crikey_ui::{
    initial_page_viewport, LauncherViewModel, NativeLauncher, NativeLauncherConfig, NativeLauncherEvent,
    PageSurface, UiEffect, ViewModel,
};
use file_provider::{file_provider_policy, FileSearchDriver, FILE_SEARCH_PLUGIN};
use std::cell::RefCell;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
#[cfg(target_os = "linux")]
use web_host::{WebHostNotice, WebHostSupervisor, WebWake};

const USAGE: &str = "\
crikey - a fast, keyboard-driven application launcher

USAGE:
    crikey                          Start the resident launcher
    crikey <COMMAND> [ARGS]

COMMANDS:
    run                             Start the launcher (use `crikey run --help`)
    settings                        Launcher settings (use `crikey settings --help`)
    plugin                          Plugin management (use `crikey plugin --help`)
    config                          Configuration inspection (use `crikey config --help`)
    catalog                         Remote catalog sources (use `crikey catalog --help`)
    dev                             Developer commands (use `crikey dev --help`)
    package                         Package commands (use `crikey package --help`)
    version                         Print version information
    help                            Print this message

TOP-LEVEL OPTIONS:
    -h, --help                      Print this message
    -V, --version                   Print version information
";
/// Queries the reported percentiles are drawn from, and results each retains.
///
/// Fixed rather than exposed as options: two percentiles only compare when both
/// runs asked the same questions, and these are the numbers the stress-scale
/// test in `crikey-benchmarks` uses, so a report from this command and a report
/// from that test describe one workload rather than two.
const BENCHMARK_QUERIES: usize = 64;
const BENCHMARK_TOP_K: usize = 20;
const APPLICATION_CATALOG_PLUGIN: &str = "builtin.crikey.applications";
fn pipeline_profile(profile: crikey_plugin_model::SchedulingProfile) -> SchedulingProfile {
    match profile {
        crikey_plugin_model::SchedulingProfile::LegacyStrict => SchedulingProfile::LegacyStrict,
        crikey_plugin_model::SchedulingProfile::LegacyOptimized => SchedulingProfile::LegacyOptimized,
        crikey_plugin_model::SchedulingProfile::Modern => SchedulingProfile::Modern,
    }
}

const RUN_USAGE: &str = "\
crikey run - start the launcher

USAGE:
    crikey run
    crikey run --set key=value [--set key=value ...]
    crikey run --help

OPTIONS:
    --set key=value                 Override a setting for this launch only
    -h, --help                      Print this message without starting the launcher
";

const DEV_USAGE: &str = "\
crikey dev - run a developer command

USAGE:
    crikey dev <COMMAND> [ARGS]

COMMANDS:
    run                             Run one modern Python plugin query
    test                            Run modern Python plugin queries
    benchmark                       Measure the catalog path
    trace-query                     Trace deterministic query scheduling
    simulate-typing                Simulate deterministic typing
    test-legacy-compat              Test one legacy package
    inspect-catalog                 Inspect one legacy package catalog
    compatibility-report            Report compatibility data files
    inspect-protocol                Inspect one native plugin protocol
    measure-activation              Measure warm activation

OPTIONS:
    -h, --help                      Print this message
";

const VERSION_USAGE: &str = "\
crikey version - print version information

USAGE:
    crikey version
";

/// The `crikey` console entry point: parse argv, run one subcommand.
pub fn cli_main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    dispatch(&args)
}

/// Where a launch was started from, which decides where a fatal startup failure
/// can be seen.
///
/// The console entry point has a terminal by construction, so stderr is the
/// whole answer there. The desktop entry point has none -- `crikey-launcher` is
/// GUI-subsystem on Windows -- so its stderr is discarded by the operating
/// system and a failed launch would otherwise be a process that vanishes with
/// no explanation anywhere. This distinguishes the two rather than logging
/// unconditionally, so `crikey run` keeps writing exactly what it writes today
/// and leaves no file behind that the operator did not ask for.
#[derive(Clone, Copy, Debug)]
enum LaunchSurface {
    /// `crikey run`, started from a terminal.
    Console,
    /// `crikey-launcher`, started from a shortcut, a tile or a bundle.
    Desktop,
}

/// The `crikey-launcher` entry point: start the launcher with no overrides.
///
/// The same call `crikey run` makes with an empty `--set` list, deliberately
/// routed through [`run_launcher`] rather than reaching past it: the two
/// executables must not be able to drift into two launchers.
pub fn start_launcher() -> ExitCode {
    run_launcher(&[], LaunchSurface::Desktop)
}

fn dispatch(args: &[String]) -> ExitCode {
    match args.first().map(String::as_str) {
        // Bare `crikey` starts the launcher rather than printing usage. The
        // first Windows hand test double-clicked `crikey.exe` from Explorer,
        // got the usage text in a console window that closed with the process,
        // and read a program working exactly as designed as a broken one. The
        // usage text is still one `--help` away, which is where someone looking
        // for it types anyway. `Desktop` rather than `Console` for the same
        // reason: a launch started by a double-click has nowhere to show a
        // fatal error, so it also needs the startup log and the dialog.
        None => run_launcher(&[], LaunchSurface::Desktop),
        Some("help") if args.len() == 1 => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("-h" | "--help") if args.len() == 1 => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("version") if args.len() == 1 => {
            println!(
                "crikey {} ({} backend)",
                env!("CARGO_PKG_VERSION"),
                App::platform_backend_name()
            );
            ExitCode::SUCCESS
        }
        Some("version") if args.len() == 2 && matches!(args[1].as_str(), "-h" | "--help") => {
            print!("{VERSION_USAGE}");
            ExitCode::SUCCESS
        }
        Some("run") => {
            if args.len() == 2 && matches!(args[1].as_str(), "-h" | "--help") {
                print!("{RUN_USAGE}");
                ExitCode::SUCCESS
            } else {
                run_launcher(&args[1..], LaunchSurface::Console)
            }
        }
        Some("help") => {
            eprintln!("crikey: `help` takes no arguments\n\n{USAGE}");
            ExitCode::from(64)
        }
        Some("version") => {
            eprintln!("crikey: `version` accepts only `--help`\n\n{VERSION_USAGE}");
            ExitCode::from(64)
        }
        Some("dev") => dev(&args[1..]),
        Some("package") => package_commands::run(&args[1..]),
        Some("plugin") => plugin_commands::run(&args[1..]),
        Some("config") => config_commands::run(&args[1..]),
        Some("settings") => settings::run(&args[1..]),
        Some("catalog") => catalog_commands::run(&args[1..]),
        Some(other) => {
            eprintln!("crikey: unknown command `{other}`\n\n{USAGE}");
            ExitCode::from(64) // EX_USAGE
        }
    }
}
fn run_launcher(args: &[String], surface: LaunchSurface) -> ExitCode {
    let mut overrides = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        let value = if argument == "--set" {
            index += 1;
            args.get(index).map(String::as_str)
        } else {
            argument.strip_prefix("--set=")
        };
        let Some(value) = value else {
            eprintln!("crikey: expected `--set key=value`\n\n{RUN_USAGE}");
            return ExitCode::from(64);
        };
        let Some((key, setting)) = value.split_once('=') else {
            eprintln!("crikey: expected `--set key=value`, got `{value}`");
            return ExitCode::from(64);
        };
        if key.is_empty() {
            eprintln!("crikey: `--set` requires a non-empty key");
            return ExitCode::from(64);
        }
        overrides.push((key.to_owned(), setting.to_owned()));
        index += 1;
    }

    match run_native_launcher(&overrides) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let diagnostic = format!("crikey: launcher failed: {message}");
            eprintln!("{diagnostic}");
            // On the desktop path that stderr line has nowhere to go, so the
            // failure is also written somewhere durable and shown to the person
            // who clicked. The argument-parsing refusals above cannot be reached
            // from `crikey-launcher`, which takes no arguments, so this is the
            // only arm that needs the second sink.
            if matches!(surface, LaunchSurface::Desktop) {
                report_desktop_startup_failure(&diagnostic);
            }
            ExitCode::from(70) // EX_SOFTWARE
        }
    }
}

/// Without validated configuration there is no authority to start a third-party
/// worker. This is separate from crash-recovery safe mode and its journal.
fn launcher_plugin_roots(
    mode: &StartupMode,
    configuration_available: bool,
    roots: &[std::path::PathBuf],
) -> Vec<std::path::PathBuf> {
    if configuration_available {
        admitted_plugin_roots(mode, roots)
    } else {
        Vec::new()
    }
}
fn run_native_launcher(overrides: &[(String, String)]) -> Result<(), String> {
    // Both of these come before any window, GPU or provider exists, and that
    // order is load-bearing. The launcher lock decides whether this process may
    // run at all, and it must refuse a second launcher on a host with no display
    // just as firmly as on one with a display; reading the disabled set first
    // also means a launch that dies in renderer startup has already said what it
    // made of the operator's configuration.
    // Exactly one launcher per user, held for the life of the process. `crikey
    // plugin install` replaces a plugin directory in place (spec 23.4), and an
    // install racing a live launcher would swap the files out from under a
    // worker mid-query. The guard is bound to a name because dropping it here
    // would release the lock immediately and prove nothing.
    let directories = StandardDirectories::for_process()
        .map_err(|error| format!("cannot resolve the standard directories: {error}"))?;
    let launcher_lock = Arc::new(LauncherLock::acquire(&directories).map_err(|error| error.to_string())?);
    let legacy_roots = discovery_roots(PluginKind::Legacy, legacy_package_roots(), &directories);
    let modern_roots = discovery_roots(PluginKind::Modern, modern_plugin_roots(), &directories);
    let native_roots = discovery_roots(PluginKind::Native, native_plugin_roots(), &directories);
    let package_roots: Vec<_> = [
        (PluginKind::Legacy, &legacy_roots),
        (PluginKind::Modern, &modern_roots),
        (PluginKind::Native, &native_roots),
    ]
    .into_iter()
    .flat_map(|(kind, roots)| roots.iter().cloned().map(move |root| (kind, root)))
    .collect();
    // The layered configuration (spec 21). Loaded ONCE and retained for the life
    // of the launch: it decides which plugins may load, it bounds the launcher's
    // own result ceiling, and it is the state published to every plugin below.
    // Loading it a second time somewhere else would be two sources of truth
    // separated by a few milliseconds.
    //
    // An unavailable configuration cannot authorize third-party admission,
    // including its configured-disabled policy. Keep the launcher/builtins
    // reachable without starting any third-party runtime on an empty fallback.
    let mut configuration = match LauncherConfiguration::load(&directories, overrides) {
        Ok(configuration) => Some(configuration),
        Err(message) => {
            eprintln!("crikey: {message}; this launch uses built-in defaults only");
            None
        }
    };
    // Which plugins the operator has switched off (spec 21.2). Read from the
    // same layered store `crikey plugin disable` writes, and consulted at
    // discovery rather than after loading: the only proof a disabled plugin did
    // not run is that no provider ever started a worker for it.
    // None's empty set is never admission authority: launcher_plugin_roots
    // supplies no third-party roots at all when configuration is unavailable.
    let disabled = configuration
        .as_ref()
        .map(|configuration| DisabledPlugins::from_ids(configuration.store.disabled_plugins()))
        .unwrap_or_default();
    // The backend is asked before the window exists, because whether the
    // desktop composites decides whether the window may be a rounded shape at
    // all -- and that is fixed at creation, not per frame.
    let app = App::new();
    let window = NativeLauncherConfig {
        composited: app.desktop_composites(),
        ..NativeLauncherConfig::default()
    };
    // Read before the config is consumed: a page opened later is laid out
    // against the window it will appear in.
    let page_window = (window.width, window.height);
    let launcher = NativeLauncher::new(window).map_err(|error| error.to_string())?;
    let render_handle = launcher.handle();
    let mut applied_appearance = crikey_ui::appearance::ResolvedAppearance::default();
    let mut applied_navigation = Arc::new(crikey_ui::navigation::CompiledNavigation::default());
    let mut navigation_dirty = true;
    let mut search = SearchService::new(app);
    if let Some(configuration) = configuration.as_ref() {
        search.set_aliases(configured_aliases(&configuration.store));
    }
    let catalog_cache_root = catalog_cache_root()?;
    let catalog_cache: Arc<dyn CatalogCache + Send + Sync> =
        Arc::new(FileCatalogCache::new(catalog_cache_root));
    search.set_catalog_cache(Arc::clone(&catalog_cache));
    let loaded_catalog = search
        .load_persisted_catalog(catalog_cache.as_ref())
        .map_err(|error| format!("cannot load persisted catalog cache: {error}"))?;
    if loaded_catalog.skipped > 0 {
        eprintln!(
            "crikey: skipped {} unreadable persisted catalog slice(s)",
            loaded_catalog.skipped
        );
    }
    if let Some(error) = search.catalog_cache_error() {
        eprintln!("crikey: catalog cache error during startup load: {error}");
    }

    let hotkey_wake = render_handle.clone();
    let mut hotkeys = search.command_hotkeys(move || {
        let _ = hotkey_wake.request_action_completion();
    });
    let mut hotkey_inputs = HotkeyInputs::new(&search);
    // The first worker completion decides authoritative combined registration
    // versus launcher-only recovery, so startup asks for approval exactly once.
    let mut hotkey_authoritative = None;

    search
        .complete_stage(StartupStage::WindowAndHotkey)
        .map_err(|error| error.to_string())?;

    let owner = PluginId(APPLICATION_CATALOG_PLUGIN.to_owned());
    let applications = search
        .discover_application_items(&owner)
        .map_err(|error| format!("application discovery failed: {error}"))?;
    search
        .replace_catalog(&owner, 1, applications)
        .map_err(|error| format!("application catalog was rejected: {error}"))?;
    if let Some(error) = search.catalog_cache_error() {
        eprintln!("crikey: application catalog cache write failed: {error}");
    }
    search
        .complete_stage(StartupStage::PersistedCatalog)
        .map_err(|error| error.to_string())?;
    // Remote catalog sources (spec 2.2, ADR-0016). Built after the persisted
    // slices are in, because the retained slice of a source that is currently
    // unreachable is exactly what keeps serving while the refresh below fails.
    // No source configured means an empty service: no thread, no socket, no
    // behaviour change of any kind.
    let mut remote_catalog = remote_catalog_service(&directories, configuration.as_ref());
    // Monotonic, and independent of the wall clock a user can move: refresh
    // intervals are durations, not appointments.
    let remote_clock = Instant::now();
    // Ranking history is restored before the first query can be accepted, so
    // the very first result list a user sees already reflects what they picked
    // last time. Restoring after `AcceptQueries` would leave a window in which
    // a query is answered from an empty history and then silently reranked.
    let selection_history = match selection_history_path() {
        Some(path) => Some(SelectionHistoryStore::new(path)),
        None => {
            eprintln!(
                "crikey: no per-user state directory (set XDG_STATE_HOME or HOME); \
                 ranking history is not kept across launches"
            );
            None
        }
    };
    if let Some(store) = selection_history.as_ref() {
        search.restore_selection_history(store.load());
    }
    // The recency term is scored against this clock, so it has to hold a real
    // wall-clock time before the first query rather than the zero a fresh
    // service starts at: at zero, every persisted selection looks like it
    // happened decades in the future and recency contributes nothing.
    let mut history_clock = HistoryClock::default();
    search.set_history_time(history_clock.advance());
    search
        .complete_stage(StartupStage::AcceptQueries)
        .map_err(|error| error.to_string())?;
    // SearchService remains the synchronous matcher and ranker. Its actual
    // result items still cross the M2 intake and presentation boundary before
    // its richer ranked/highlighted rows become visible.
    let pipeline_bounds = pipeline_config(configuration.as_ref());
    let mut query_pipeline = QueryPipeline::new(pipeline_bounds);
    query_pipeline
        .register_plugin(owner.clone(), application_provider_policy())
        .map_err(|error| {
            format!("cannot register the application provider with the query pipeline: {error}")
        })?;

    // Legacy plugins join the live query path here, not only the `crikey dev`
    // commands. Without this the Legacy Compatibility Layer would never load a
    // real package or serve a suggestion through the pipeline that `crikey run`
    // drives (spec 14.5; roadmap M3). No modern worker is required at this
    // milestone, so the required-worker milestone is trivially complete and is
    // acknowledged only to reach the legacy milestone in specification order.
    search
        .complete_stage(StartupStage::RequiredWorkers)
        .map_err(|error| error.to_string())?;

    // Startup recovery (spec 24.2). The journal is opened and the attempt is
    // committed BEFORE any third-party runtime loads: a launch that dies while
    // loading a plugin must leave that attempt on disk, and the mode it was
    // admitted under has to gate every provider below.
    let mut journal = match startup_journal_path() {
        Some(path) => Some(StartupJournal::load(&path)),
        None => {
            eprintln!(
                "crikey: no per-user state directory (set XDG_STATE_HOME or HOME); \
                 startup recovery is disabled for this launch"
            );
            None
        }
    };
    if let Some(blamed) = journal
        .as_ref()
        .map(StartupJournal::active_during_abnormal_shutdown)
        .filter(|blamed| !blamed.is_empty())
    {
        let names = blamed
            .iter()
            .map(|id| id.0.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!("crikey: previous shutdown was abnormal; plugins then active: {names}");
    }
    let startup_mode = match journal.as_mut() {
        Some(journal) => {
            let mode = journal.begin_startup(std::slice::from_ref(&owner));
            commit_startup_journal(journal);
            mode
        }
        None => StartupMode::Normal,
    };
    if let StartupMode::SafeMode { consecutive_failures } = startup_mode {
        eprintln!(
            "crikey: safe mode after {consecutive_failures} consecutive failed startups; \
             third-party plugins are disabled (spec 24.2)"
        );
    }
    // The record from here on is owned by a ledger shared with the renderer
    // callback: the composition root refreshes the active plugin set as each
    // provider comes up, and the callback is what proves the renderer started.
    let ledger = StartupLedger::new(journal);
    // Every third-party runtime is gated, not just the native one: a safe-mode
    // boot that still spawns a legacy or modern interpreter would defeat 24.2.
    let mut active_plugins = vec![owner.clone()];
    let mut legacy_pipeline = QueryPipeline::new(pipeline_bounds);
    let legacy_cache_root = legacy_cache_root()?;
    let mut legacy_provider = LegacyProvider::load(
        &mut legacy_pipeline,
        &launcher_plugin_roots(&startup_mode, configuration.is_some(), &legacy_roots),
        legacy_cache_root,
        crikey_app::LegacyDirectories {
            user_config: Some(directories.config_dir().to_path_buf()),
            installed_packages: Some(directories.plugin_dir(PluginKind::Legacy)),
        },
        LegacyDeadlines::default(),
        &disabled,
    );
    // Apply persisted profile overrides after discovery. Provider loading owns
    // registration, so this is the first point at which every runtime's
    // discovered plugin id is available to the production pipeline.
    if let Some(configuration) = configuration.as_ref() {
        for plugin in legacy_provider.plugins() {
            if let Some(profile) = configuration.store.scheduling_profile(plugin) {
                let _ = legacy_pipeline.set_scheduling_profile(plugin, pipeline_profile(profile));
            }
        }
    }
    // A legacy plugin publishes its searchable rows from `on_catalog`, so a
    // launcher that never asks for one serves nothing from it but live
    // suggestions (spec 14.8). Admission happens here; the callback itself
    // runs on the supervisor thread the driver spawns below.
    // The plugin list is copied out before the loop because
    // `request_catalog_build` needs `&mut legacy_provider`: iterating the
    // borrowed slice would hold the provider immutably for the whole loop.
    let legacy_plugins: Vec<PluginId> = legacy_provider.plugins().to_vec();
    for plugin in &legacy_plugins {
        if let Err(error) = legacy_provider.request_catalog_build(plugin, 1, crikey_core::Generation::ZERO) {
            eprintln!("crikey: legacy catalog request refused for {}: {error}", plugin.0);
        }
    }
    for entry in legacy_provider.unavailable() {
        eprintln!(
            "crikey: legacy plugin unavailable ({}): {}",
            entry.package, entry.reason
        );
    }
    active_plugins.extend_from_slice(legacy_provider.plugins());
    // Committed before the supervisor is spawned and before anything below can
    // fail: a launch that dies between two providers must leave behind the
    // plugins that were active at that moment, not the set it would have had
    // if it had finished (spec 24.2).
    ledger.borrow_mut().record_active(&active_plugins);
    // Truthful staging (spec 25.6): the milestone is acknowledged only now that
    // legacy loading has actually completed.
    search
        .complete_stage(StartupStage::LegacyPlugins)
        .map_err(|error| error.to_string())?;
    // Workers only wake the host. The UI thread owns the complete canonical
    // merge, so an individual provider cannot publish a partial frame over it.
    let legacy_publish_handle = render_handle.clone();
    let legacy_driver = LegacyDriver::spawn(legacy_provider, legacy_pipeline, move |_| {
        let _ = legacy_publish_handle.request_provider_answer();
    });

    // Modern python plugins join the same live query path, driven off the UI
    // thread by their own supervisor (spec 15.6; acceptance 31.10). Discovery
    // scans `CRIKEY_MODERN_PLUGIN_ROOTS`; an unset variable loads nothing, so
    // `crikey run` behaves exactly as before on a host with no modern plugins.
    // A crashing interpreter degrades to a recorded diagnostic and never aborts
    // the process (contract §8), so no load failure here is fatal to the launch.
    let mut modern_pipeline = QueryPipeline::new(pipeline_bounds);
    let cache_root = modern_cache_root()?;
    let mut modern_provider = ModernProvider::load(
        &mut modern_pipeline,
        &launcher_plugin_roots(&startup_mode, configuration.is_some(), &modern_roots),
        modern_index_root(),
        cache_root,
        &disabled,
    );
    if let Some(configuration) = configuration.as_ref() {
        for plugin in modern_provider.plugins() {
            if let Some(profile) = configuration.store.scheduling_profile(plugin) {
                let _ = modern_pipeline.set_scheduling_profile(plugin, pipeline_profile(profile));
            }
        }
    }
    // Before any build is requested: a plugin that refuses catalog persistence
    // must have last run's slice withdrawn even if its build never completes.
    for (plugin, persist) in modern_provider.catalog_declarations() {
        search.set_catalog_persistence(&plugin, persist);
    }
    let mut admitted_configuration_packages = modern_provider.take_configuration_packages();
    let modern_plugins = modern_provider.plugins().to_vec();
    for plugin in modern_plugins {
        if let Err(error) = modern_provider.request_catalog_build(&plugin, 1, crikey_core::Generation::ZERO) {
            eprintln!("crikey: modern catalog request refused for {}: {error}", plugin.0);
        }
    }
    for entry in modern_provider.unavailable() {
        eprintln!(
            "crikey: modern plugin unavailable ({}): {}",
            entry.package, entry.reason
        );
    }
    active_plugins.extend_from_slice(modern_provider.plugins());
    ledger.borrow_mut().record_active(&active_plugins);
    // Like legacy, modern outcomes are folded only by the host.
    let modern_publish_handle = render_handle.clone();
    let modern_driver = ModernDriver::spawn(modern_provider, modern_pipeline, move |_| {
        let _ = modern_publish_handle.request_provider_answer();
    });

    // Native plugins use the same asynchronous query boundary as the legacy
    // and modern providers. Discovery is intentionally empty unless the
    // operator names native package roots (spec 16.1, 16.6).
    let mut native_pipeline = QueryPipeline::new(pipeline_bounds);
    let mut native_provider = NativeProvider::load(
        &mut native_pipeline,
        &launcher_plugin_roots(&startup_mode, configuration.is_some(), &native_roots),
        &disabled,
    );
    if let Some(configuration) = configuration.as_ref() {
        for plugin in native_provider.plugins() {
            if let Some(profile) = configuration.store.scheduling_profile(plugin) {
                let _ = native_pipeline.set_scheduling_profile(plugin, pipeline_profile(profile));
            }
        }
    }
    // Before any build is requested: a plugin that refuses catalog persistence
    // must have last run's slice withdrawn even if its build never completes.
    for (plugin, persist) in native_provider.catalog_declarations() {
        search.set_catalog_persistence(&plugin, persist);
    }
    admitted_configuration_packages.extend(native_provider.take_configuration_packages());
    let native_plugins = native_provider.plugins().to_vec();
    for plugin in native_plugins {
        if let Err(error) = native_provider.request_catalog_build(&plugin, 1, crikey_core::Generation::ZERO) {
            eprintln!("crikey: native catalog request refused for {}: {error}", plugin.0);
        }
    }
    for entry in native_provider.unavailable() {
        eprintln!(
            "crikey: native plugin unavailable ({}): {}",
            entry.package, entry.reason
        );
    }
    active_plugins.extend_from_slice(native_provider.plugins());
    ledger.borrow_mut().record_active(&active_plugins);
    let native_publish_handle = render_handle.clone();
    let native_driver = NativeDriver::spawn(
        native_provider,
        native_pipeline,
        Box::new(move |_| {
            let _ = native_publish_handle.request_provider_answer();
        }),
    );
    // The host's own file search joins the live query path here. It gets its own
    // pipeline because its policy is its own: it debounces where the
    // application provider fires on the leading edge, and one pipeline cannot
    // hold two answers to when a query should be dispatched.
    let file_owner = PluginId(FILE_SEARCH_PLUGIN.to_owned());
    let mut file_pipeline = QueryPipeline::new(pipeline_bounds);
    file_pipeline
        .register_plugin(file_owner.clone(), file_provider_policy())
        .map_err(|error| format!("cannot register the file provider with the query pipeline: {error}"))?;
    // The worker cannot build this provider's frame: its items are ranked
    // against the catalog by a service that lives on the UI thread. So the
    // driver only says "there is an answer", and the merge happens on the next
    // turn of the event loop, which this wake is what causes.
    let file_wake_handle = render_handle.clone();
    let file_driver = FileSearchDriver::spawn(
        file_owner.clone(),
        file_pipeline,
        // Built on the driver's own worker thread rather than here: a platform
        // backend need not be `Send`, and this one never has to be.
        Box::new(|| Box::new(App::new())),
        move || {
            let _ = file_wake_handle.request_provider_answer();
        },
    );
    // Page frames and action completions are produced on the native
    // supervisor's threads, so they need the same wake the file driver uses:
    // the loop is asleep between keystrokes, and a page that only repainted
    // when the user pressed an unrelated key would look frozen.
    let page_wake_handle = render_handle.clone();
    native_driver.set_wake(move || {
        let _ = page_wake_handle.request_provider_answer();
    });
    // Action terminals have process lifetime, not presentation lifetime. Drain
    // them while hidden too, without reactivating a retired launcher session.
    let action_wake_handle = render_handle.clone();
    native_driver.set_action_wake(move || {
        let _ = action_wake_handle.request_action_completion();
    });
    let action_wake_handle = render_handle.clone();
    modern_driver.set_action_wake(move || {
        let _ = action_wake_handle.request_action_completion();
    });
    let action_wake_handle = render_handle.clone();
    legacy_driver.set_action_wake(move || {
        let _ = action_wake_handle.request_action_completion();
    });
    // Plugin-owned actions use the same exact-owner endpoints and budget
    // handles retained by the provider drivers. Registering this router before
    // the event loop makes `crikey run` execute selected legacy/modern/native
    // actions instead of falling through to host launch handling.
    let mut action_router = PluginActionRouter::default();
    action_router
        .register(legacy_driver.plugins(), legacy_driver.action_executor())
        .map_err(|error| format!("cannot register legacy action runtime: {error}"))?;
    action_router
        .register_with_permissions(modern_driver.permissions(), modern_driver.action_executor())
        .map_err(|error| format!("cannot register modern action runtime: {error}"))?;
    action_router
        .register_with_permissions(native_driver.permissions(), native_driver.action_executor())
        .map_err(|error| format!("cannot register native action runtime: {error}"))?;
    // The discovered-application catalog is the host's own, published under a
    // builtin owner with no plugin runtime. It still has to appear in the
    // grant map: the launch gate refuses an owner it does not know, and
    // without this line `crikey run` would refuse to launch the applications
    // it discovered itself.
    action_router
        .register_host_catalog(PluginId(APPLICATION_CATALOG_PLUGIN.to_owned()))
        .map_err(|error| format!("cannot register the application catalog grants: {error}"))?;
    // The file provider is the host's own too, and needs the same entry for the
    // same reason: without it every file row would render and then refuse to
    // open, because the host-mediated gate refuses an owner it does not know.
    action_router
        .register_host_catalog(file_owner.clone())
        .map_err(|error| format!("cannot register the file provider grants: {error}"))?;
    // One `Arc`, shared. The legacy driver needs the same router the search
    // service uses: a host-mediated action a legacy plugin asks for is gated by
    // exactly the grants registered above, and a second router would be a
    // second answer to the same question.
    let action_router = Arc::new(action_router);
    legacy_driver.set_plugin_action_router(Arc::clone(&action_router));
    search.set_plugin_action_router(action_router);
    // The first publication (spec 21.4). Flushed rather than coalesced: startup is
    // not a burst of edits, and a plugin whose `on_configuration` decides where to
    // look for its data must be told before it serves its first query.
    if let Some(configuration) = configuration.as_mut() {
        configuration.seed(Instant::now());
        if let Some(state) = configuration.publisher.flush() {
            publish_configuration(&modern_driver, &native_driver, state.plugins().clone());
        }
    }
    let query_clock = Instant::now();

    let activation_handle = render_handle.clone();
    let mut view_model = LauncherViewModel::new();
    apply_interface_preferences(
        configuration.as_ref().map(|configuration| &configuration.store),
        &render_handle,
        &mut view_model,
        &mut applied_navigation,
    );
    activation_handle
        .request_activation()
        .map_err(|error| error.to_string())?;
    // `request_activation` only QUEUES an event: the window and GPU are built
    // later, in the event loop's `resumed`, and can still fail terminally
    // there. Readiness is therefore recorded by the callback below, on the
    // first event the loop actually delivers - see `ready_on_first_event`.
    let history_expiry = Duration::from_secs(24 * 60 * 60);
    let mut query_history = per_user_state_dir().map_or_else(
        || crikey_app::QueryHistoryStore::session(history_expiry),
        |dir| crikey_app::QueryHistoryStore::new(dir.join("query-history.json"), history_expiry),
    );
    settings::apply_navigation_preferences(
        configuration.as_ref().map(|configuration| &configuration.store),
        &mut view_model,
        &mut query_history,
    );
    // The settings panel has content before the user opens it, because the one
    // occasion it opens by itself is a hotkey that could not be bound — and a
    // panel that came up empty on exactly that occasion would be no better than
    // the silence it replaces.
    view_model.set_settings(crikey_app::launcher_settings::rows(
        configuration.as_ref().map(|configuration| &configuration.store),
    ));
    // And the hint line's visibility, from the same store, before the first
    // frame: a launcher that showed the hints once and hid them on the next
    // activation would look like the setting had not taken.
    view_model.set_show_hints(crikey_app::launcher_settings::configured_show_hints(
        configuration.as_ref().map(|configuration| &configuration.store),
    ));
    // And the window's shape, from that same store, for the same reason: the
    // corners are drawn once per frame, so a launcher that came up round and
    // squared off on the next activation would look like the setting had not
    // taken.
    view_model.set_rounded_corners(crikey_app::launcher_settings::configured_rounded_corners(
        configuration.as_ref().map(|configuration| &configuration.store),
    ));
    view_model.set_preview_ratio(crikey_app::launcher_settings::configured_preview_split(
        configuration.as_ref().map(|configuration| &configuration.store),
    ));
    let preview_wake = render_handle.clone();
    let mut previews = crikey_app::PreviewService::new(&native_driver, &modern_driver, move || {
        let _ = preview_wake.request_provider_answer();
    });
    let preference_wake = render_handle.clone();
    let mut preference_worker = command_preferences::PreferenceWorker::spawn(
        search.command_preferences_store(),
        configuration
            .as_ref()
            .map(|configuration| configuration.store.clone()),
        directories.clone(),
        overrides.to_vec(),
        Some(administrator_policy_path(DirectoryConvention::current())),
        (
            resident_schema_roots(&directories, &modern_roots, &native_roots),
            admitted_configuration_packages,
        ),
        move || {
            let _ = preference_wake.request_action_completion();
        },
    )?;
    let history_wake = render_handle.clone();
    let history_writer = command_history::HistoryWorker::spawn(selection_history.clone(), move || {
        let _ = history_wake.request_action_completion();
    })?;
    // The built-in calculator, holding this session's clipboard if it has one.
    // Taken here, before the event loop, and then owned by the closure for the
    // rest of the process: on X11 a copied value is served by the client that
    // owns the selection, so the clipboard has to outlive every copy made
    // through it, and this is the one place in the launcher with that lifetime.
    // Still an `Option`: a session with no display server has no clipboard, and
    // the calculator renders its row and explains itself instead of pretending
    // a copy happened.
    let mut calculator = Calculator::new(search.clipboard());
    #[cfg(target_os = "linux")]
    let mut web_page = {
        // The manager thread and WPE process are both lazy: a launcher that
        // never opens an admitted web page pays no process or thread startup
        // cost.
        let web_wake_handle = render_handle.clone();
        let web_wake: WebWake = Arc::new(move || {
            let _ = web_wake_handle.request_provider_answer();
        });
        WebPageRuntime::new(
            directories.data_dir().join("web-storage"),
            web_wake,
            initial_page_viewport(page_window.0, page_window.1, &applied_appearance),
        )
    };
    #[cfg(not(target_os = "linux"))]
    let mut web_page = WebPageRuntime::new();
    let controls = vec![
        native_driver.control(),
        modern_driver.control(),
        legacy_driver.control(),
    ];
    let owner_wake = render_handle.clone();
    let (package_owner, owner_requests) = settings::ResidentOwner::new(
        controls.clone(),
        Arc::new(move || {
            let _ = owner_wake.request_action_completion();
        }),
    );
    let jobs_wake = render_handle.clone();
    let mut settings_management = settings::Management::new();
    let mut package_jobs = settings_management.package_worker(crikey_app::package_jobs::PackageJobs::new(
        directories.clone(),
        package_roots,
        Some(crikey_app::package_jobs::ResidentPackageAccess::new(
            Arc::clone(&launcher_lock),
            package_owner.clone(),
        )),
        preference_worker.package_configuration(),
        Arc::new(move || {
            let _ = jobs_wake.request_action_completion();
        }),
    ));
    let mut settings_revision = configuration
        .as_ref()
        .map(|configuration| configuration.store.revision());
    let mut stop_epochs = crikey_app::runtime_control::StopEpoch::default();
    let mut closed_epoch = None;
    let mut shutdown_worker: Option<std::thread::JoinHandle<()>> = None;
    let (shutdown_done, shutdown_result) = std::sync::mpsc::sync_channel::<Result<(), ()>>(1);
    let mut configuration_shutdown_started = false;
    let shutdown_failure = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown_failure_note = Arc::clone(&shutdown_failure);
    // Keep the same allocation beyond destruction of every callback-owned service.
    let _held_launcher_lock = Arc::clone(&launcher_lock);
    let runtime_owners: Vec<_> = controls
        .iter()
        .flat_map(|control| control.startup_owners().iter().cloned())
        .collect();
    let mut retained = RetainedRows::default();
    let mut action_origins = std::collections::BTreeMap::new();
    let mut typed_requests = std::collections::BTreeMap::new();
    let mut view_requests: PendingViewRequests = std::collections::BTreeMap::new();
    let mut latest_view_refresh: Option<(
        crikey_ui::ViewId,
        crikey_core::structured_view::ViewRefreshReason,
    )> = None;
    let mut action_activity = std::collections::BTreeMap::new();
    let mut view_actions = std::collections::BTreeSet::new();
    let mut live_standard: Option<std::sync::Arc<crikey_ui::standard_view::StandardSurface>> = None;
    let mut standard_activation_session = None;
    let mut command_projection_dirty = true;
    let mut active_root_query = String::new();
    let mut pending_command_learning: std::collections::BTreeMap<
        crikey_app::ActionRequestId,
        crikey_app::CommandLearning,
    > = std::collections::BTreeMap::new();
    let mut pending_ordinary_learning = std::collections::BTreeMap::new();
    let mut pending_typed_items = std::collections::BTreeMap::new();
    let mut ranking_reset_pending = false;
    let mut quit_after_history_reset = false;
    let mut deferred_learning = Vec::new();
    let mut ordinary_catalog_state = crikey_app::OrdinaryProviderState::Pending;
    let mut last_ordinary_evidence = Vec::new();
    let mut command_projection_revision = 0;
    let mut command_management_revision = None;
    let mut command_failure_notice = None;
    let mut configuration_retry = Instant::now();
    let mut hotkey_intent = 0u64;
    let mut hotkey_presentations = std::collections::BTreeMap::new();
    let mut prepared_activation = false;
    let mut hotkey_report = crikey_app::ReconcileReport::default();
    retained.max_results = Some(pipeline_bounds.limits.max_items_per_query);
    // Per-plugin refusal totals already reported, so a growing counter is
    // announced once per increase rather than on every turn of the loop.
    let mut reported_refusals: std::collections::BTreeMap<PluginId, crikey_app::ConcurrencyRefusals> =
        std::collections::BTreeMap::new();
    let outcome = launcher
        .run(ready_on_first_event(Rc::clone(&ledger), move |event| {
            // Service package ownership before admitting any further plugin effects.
            while let Ok(request) = owner_requests.try_recv() {
                let epoch = match closed_epoch {
                    Some(epoch) => epoch,
                    None => match stop_epochs.advance() {
                        Ok(epoch) => { closed_epoch = Some(epoch); epoch }
                        Err(_) => { let _ = request.reply.try_send(Err(crikey_app::package_jobs::JobError::new("stop-epoch", "Runtime shutdown epoch unavailable"))); continue; }
                    },
                };
                if matches!(package_owner.gate.state(), crikey_app::runtime_control::PluginAdmission::FailedClosed { .. }) {
                    let _ = request.reply.try_send(Err(crikey_app::package_jobs::JobError::new("runtime-failed-closed", "Runtime reconciliation failed; restart the launcher")));
                    continue;
                }
                let mut failed = package_owner.gate.close(epoch).is_err();
                for control in &controls { failed |= control.admission().close(epoch).is_err(); }
                hotkey_intent = hotkey_intent.checked_add(1).expect("shortcut intent exhausted");
                for id in action_origins.keys() { search.cancel_action(id); }
                action_origins.clear();
                hotkey_presentations.clear();
                view_requests.clear();
                latest_view_refresh = None;
                if let Some(surface) = view_model.standard_surface().cloned() {
                    search.retire_view(&surface.owner, surface.context.session);
                    view_model.standard_unavailable();
                }
                view_model.retire_inline_arguments();
                for owner in &runtime_owners { previews.retire_for_foreground(&mut view_model, owner); }
                view_model.close_page();
                search.close_page();
                web_page.close("package mutation closes all plugin pages");
                failed |= settings::retire_package_commands(&mut search, &preference_worker, &hotkeys, &runtime_owners).is_err();
                command_projection_dirty = true;
                let mut bundle = package_owner.request_stop(epoch, web_page.request_shutdown(epoch));
                bundle.failed |= failed;
                if let Err(std::sync::mpsc::TrySendError::Full(Ok(bundle))
                    | std::sync::mpsc::TrySendError::Disconnected(Ok(bundle))) = request.reply.try_send(Ok(bundle)) {
                    let gate = package_owner.gate.clone();
                    let wake = render_handle.clone();
                    std::thread::spawn(move || {
                        let _ = bundle.settle();
                        // An abandoned owner request has no reconciliation
                        // lease. Physical settlement never reauthorizes it.
                        gate.finish(epoch, false);
                        let _ = wake.request_action_completion();
                    });
                }
            }
            settings_management.observe_runtime_state(package_owner.gate.state());
            settings_management.drain(view_model.view(), &preference_worker, package_jobs.as_ref());
            if let Ok(result) = shutdown_result.try_recv() {
                if result.is_err() {
                    shutdown_failure_note.store(true, std::sync::atomic::Ordering::Release);
                    view_model.set_navigation_notice("Shutdown teardown failed; all plugin admission remains closed".into());
                }
                if !configuration_shutdown_started {
                    configuration_shutdown_started = true;
                    if let Some(worker) = preference_worker.take_shutdown() {
                        let done = shutdown_done.clone();
                        let wake = render_handle.clone();
                        shutdown_worker = Some(std::thread::spawn(move || {
                            let _ = done.send(worker.join().map_err(|_| ()));
                            let _ = wake.request_action_completion();
                        }));
                    } else { let _ = render_handle.request_exit(); }
                } else { let _ = render_handle.request_exit(); }
            }
            let event = if quit_after_history_reset { NativeLauncherEvent::ActionCompletion } else { event };
            if matches!(&event, NativeLauncherEvent::Command { command, .. } if command_advances_activity(command))
                || matches!(&event, NativeLauncherEvent::TypedInput { .. })
                || matches!(&event, NativeLauncherEvent::Activated) && !prepared_activation
            {
                for id in std::mem::take(&mut view_actions) { search.cancel_action(&id); }
                hotkey_intent = hotkey_intent.checked_add(1).expect("shortcut intent exhausted");
            }
            let mut hotkey_receipts = hotkeys.drain_events();
            if quit_after_history_reset { hotkey_receipts.clear(); }
            if !hotkey_receipts.is_empty() {
                view_model.clear_standard_activation();
                standard_activation_session = None;
                hotkey_intent = hotkey_intent.checked_add(1).expect("shortcut intent exhausted");
            }
            let mut page_failure_status = None;
            while let Some(completion) = preference_worker.take() {
                hotkey_authoritative = Some(
                    settings_management.observe_configuration_authority(completion.state),
                );
                if let Some(outcome) = completion.command_edit {
                    view_model.command_edit_completed(outcome);
                }
                if let Some(outcome) = completion.setting_edit {
                    view_model.setting_edit_completed(outcome);
                }
                let current = configuration.as_ref().is_none_or(|configuration| {
                    configuration.store.revision() == completion.based_on
                        || completion
                            .config
                            .as_ref()
                            .is_some_and(|store| store.revision() == configuration.store.revision())
                });
                if !current {
                    let _ = preference_worker.submit(command_preferences::Request::Poll);
                    view_model.set_navigation_notice(
                        "Configuration changed again; refreshing the effective saved state".into(),
                    );
                    continue;
                }
                if let Some(store) = completion.config {
                    let revision = store.revision();
                    settings_management.configuration_loaded(
                        settings_revision.as_ref() != Some(&revision),
                        hotkey_authoritative == Some(true),
                        view_model.view(),
                        &preference_worker,
                    );
                    settings_revision = Some(revision);
                    if let Some(configuration) = configuration.as_mut() {
                        configuration.store = store;
                    } else {
                        configuration = Some(LauncherConfiguration::from_store(store));
                    }
                    let configuration = configuration
                        .as_mut()
                        .expect("a completed load publishes a configuration");
                    configuration.reload_interval = millis(&configuration.store, KEY_RELOAD_INTERVAL_MS);
                    configuration.seed(Instant::now());
                    configuration.reloaded = true;
                    command_projection_dirty = true;
                }
                if let Some(snapshot) = completion.preferences {
                    search.publish_command_preferences(snapshot);
                    command_projection_dirty = true;
                }
                if let Some(report) = completion.report {
                    view_model.set_navigation_notice(report);
                }
            }
            while let Some(completion) = history_writer.take() {
                match completion.result {
                    Ok(Some(snapshot)) => {
                        search.restore_selection_history(snapshot);
                        command_projection_dirty = true;
                        view_model.set_navigation_notice(
                            "Learned item ranking reset; preferences and command recents retained".into(),
                        );
                    }
                    Ok(None) => {}
                    Err(message) => view_model.set_navigation_notice(message),
                }
                if completion.reset {
                    ranking_reset_pending = false;
                    search.set_history_reset_pending(false);
                    let had_deferred = !deferred_learning.is_empty();
                    for learning in deferred_learning.drain(..) {
                        if let Err(message) = command_history::Learning::publish(learning, &mut search) {
                            view_model.set_navigation_notice(message.into());
                        }
                    }
                    if had_deferred {
                        command_projection_dirty = true;
                        if let Err(message) = history_writer.save(search.selection_history_snapshot()) {
                            view_model.set_navigation_notice(message);
                        }
                    }
                }
            }
            // Live configuration (spec 21.4). Checked once per turn of the loop:
            // the reloader re-stats its files at most every
            // `launcher.configuration-reload-interval-ms`, and the publisher
            // hands over a state only once the edits have settled. The honest
            // bound is that an idle launcher with no events pending notices a
            // change on its next event — which is before it answers the query
            // the user is about to type, because the provider drivers take a
            // configuration publication ahead of a queued query.
            if configuration.is_none()
                && configuration_retry.elapsed() >= Duration::from_millis(500)
                && preference_worker
                    .submit(command_preferences::Request::Poll)
                    .is_ok()
            {
                configuration_retry = Instant::now();
            }
            if let Some(configuration) = configuration.as_mut() {
                if let Some(state) = configuration.poll(Instant::now(), &preference_worker) {
                    publish_configuration(&modern_driver, &native_driver, state);
                }
                if configuration.take_reloaded() {
                    navigation_dirty |= apply_interface_preferences(Some(&configuration.store), &render_handle, &mut view_model, &mut applied_navigation);
                    command_projection_dirty |= retained.configure(&configuration.store);
                    view_model.set_settings(crikey_app::launcher_settings::rows(Some(&configuration.store)));
                    view_model.set_show_hints(crikey_app::launcher_settings::configured_show_hints(Some(&configuration.store)));
                    view_model.set_rounded_corners(crikey_app::launcher_settings::configured_rounded_corners(Some(
                        &configuration.store,
                    )));
                    view_model
                        .set_preview_ratio(crikey_app::launcher_settings::configured_preview_split(Some(&configuration.store)));
                    settings::apply_navigation_preferences(
                        Some(&configuration.store),
                        &mut view_model,
                        &mut query_history,
                    );
                    // Aliases are host configuration, so a hand edit takes
                    // effect on the next query rather than the next restart.
                    search.set_aliases(configured_aliases(&configuration.store));
                }
            }
            // Remote catalog sources (spec 2.2, ADR-0016). Both calls return
            // immediately: `poll` starts a fetch on a thread of its own and
            // `apply` admits only documents that already finished, through the
            // same publication edge the provider catalog results below use.
            // Nothing here is reachable from the query path, and a launcher
            // with no source configured skips it entirely (README invariant 2).
            let mut catalog_query_refresh = false;
            if closed_epoch.is_none() && !remote_catalog.is_idle() {
                let now_ms = u64::try_from(remote_clock.elapsed().as_millis()).unwrap_or(u64::MAX);
                remote_catalog.poll(now_ms);
                let (reports, published) = apply_remote_catalog(
                    &mut remote_catalog,
                    &mut search,
                    now_ms,
                    &mut ordinary_catalog_state,
                );
                catalog_query_refresh |= published;
                for report in reports {
                    eprintln!("crikey: {report}");
                }
            }
            // Fold any legacy rows the supervisor produced since the last turn
            for completion in search.poll_action_completions() {
                if closed_epoch.is_some() {
                    // Drain physical terminals without reviving UI/navigation effects.
                    view_actions.remove(&completion.request_id);
                    typed_requests.remove(&completion.request_id);
                    view_requests.remove(&completion.request_id);
                    action_activity.remove(&completion.request_id);
                    pending_command_learning.remove(&completion.request_id);
                    pending_ordinary_learning.remove(&completion.request_id);
                    pending_typed_items.remove(&completion.request_id);
                    continue;
                }
                view_actions.remove(&completion.request_id);
                if let Some((owner, producer, view, _intent)) = view_requests.remove(&completion.request_id) {
                    if view_model.view().is_some_and(|(current, _)| current == view) {
                        match completion.outcome {
                            Ok(ActionEffect::View(reply)) => {
                                let context = reply.context.clone();
                                let latest = latest_view_refresh.take().filter(|(target, _)| *target == view);
                                // Capture the latest P3 intent before changing the admitted descriptor.
                                let next_request = latest.and_then(|(_, reason)| view_model.standard_refresh_request(reason));
                                let installed = if latest.is_some() {
                                    view_model.adopt_standard_revision(&owner, producer, reply)
                                } else {
                                    view_model.publish_standard_view(owner.clone(), producer, reply)
                                };
                                if installed {
                                    if let Some(request) = next_request {
                                        begin_standard_refresh(&search, &mut view_model, &mut view_requests, hotkey_intent, request);
                                    }
                                } else if search.view_current(&owner, &context) {
                                    search.retire_view(&owner, context.session);
                                }
                            }
                            _ => {
                                latest_view_refresh = None;
                                if let Some(surface) = view_model.standard_surface() {
                                    search.retire_view(&surface.owner, surface.context.session);
                                    view_model.standard_unavailable();
                                }
                                view_model.set_navigation_notice("View unavailable. Go Back or open Settings.".into());
                            }
                        }
                    } else if let Ok(ActionEffect::View(reply)) = completion.outcome {
                        if search.view_current(&owner, &reply.context) {
                            search.retire_view(&owner, reply.context.session);
                        }
                    }
                    continue;
                }
                // Success evidence belongs to admission, not to the still-current
                // presentation. Drain it once before any navigation/typed early exit.
                if let Some(learning) = take_success_learning(
                    &completion,
                    &mut pending_command_learning,
                    &mut pending_ordinary_learning,
                    &mut pending_typed_items,
                    || history_clock.advance(),
                ) {
                    command_projection_dirty = true;
                    if let Err(message) = publish_learning(
                        learning,
                        &mut search,
                        &history_writer,
                        ranking_reset_pending,
                        &mut deferred_learning,
                    ) {
                        view_model.set_navigation_notice(message);
                    }
                }
                if let Ok(ActionEffect::Navigate { outcome, producer }) = &completion.outcome {
                    let activity = action_activity.remove(&completion.request_id);
                    let typed = typed_requests.remove(&completion.request_id);
                    let current_typed = typed.is_some_and(|(revision, draft, view, generation)| view_model.accepts_typed_draft(revision, draft, view, generation));
                    let origin = action_origins.remove(&completion.request_id).flatten();
                    let current_origin = origin.is_some_and(|(view, session)| render_handle.is_visible_session(session) && view_model.view().is_some_and(|(current, _)| current == view));
                    let deliberate = hotkey_presentations.remove(&completion.request_id).is_some_and(|intent| intent == hotkey_intent);
                    if (current_typed || current_origin) && activity == Some(hotkey_intent) || deliberate {
                        if deliberate && !view_model.is_visible() {
                            activate_launcher_session(&mut search, &mut view_model, &mut web_page);
                            if render_handle.request_activation().is_ok() { prepared_activation = true; }
                        }
                        let previous = view_model.standard_surface().cloned();
                        if let Some(request) = view_model.open_standard_route(completion.plugin.clone(), *producer, outcome.clone()) {
                            if let Some(old) = previous { search.retire_view(&old.owner, old.context.session); }
                            web_page.close("standard route opened");
                            search.close_page();
                            match search.request_view(&completion.plugin, *producer, request) {
                                Ok(id) => { view_requests.insert(id, (completion.plugin.clone(), *producer, view_model.view().unwrap().0, hotkey_intent)); }
                                Err(_) => view_model.set_navigation_notice("View unavailable. Go Back or open Settings.".into()),
                            }
                        }
                    }
                    continue;
                }
                action_activity.remove(&completion.request_id);
                if let Some((revision, draft_revision, view, generation)) =
                    typed_requests.remove(&completion.request_id)
                {
                    let outcome = match completion.outcome {
                        Ok(ActionEffect::Typed(outcome)) => outcome,
                        _ => crikey_core::structured_arguments::SubmissionOutcome::Failed(
                            crikey_core::structured_arguments::SubmissionFailureCode::Failed,
                        ),
                    };
                    if view_model.accepts_typed_draft(revision, draft_revision, view, generation) {
                        view_model.inline_arguments_completed(revision, draft_revision, outcome);
                    }
                    continue;
                }
                let origin = action_origins.remove(&completion.request_id).flatten();
                let may_present = origin.is_some_and(|(view, session)| {
                    render_handle.is_visible_session(session)
                        && view_model.view().is_some_and(|(current, _)| current == view)
                });
                let deliberate = hotkey_presentations
                    .remove(&completion.request_id)
                    .is_some_and(|intent| intent == hotkey_intent);
                let mut may_present = may_present;
                if deliberate && matches!(&completion.outcome, Ok(ActionEffect::ShowPage { .. })) {
                    if render_handle.is_visible() {
                        may_present = true;
                    } else {
                        activate_launcher_session(&mut search, &mut view_model, &mut web_page);
                        if render_handle.request_activation().is_ok() {
                            prepared_activation = true;
                            may_present = true;
                        }
                    }
                }
                if !may_present {
                    // Draining still releases endpoint admission/budgets. A
                    // completion from a hidden or replaced view cannot open a
                    // page or attach status to the next launcher session.
                    if let Err(error) = completion.outcome {
                        eprintln!(
                            "crikey: action failed ({} / {}): {error}",
                            completion.plugin.0,
                            completion
                                .action_id
                                .as_ref()
                                .map_or("default callback", |action| action.0.as_str())
                        );
                    }
                    continue;
                }
                let message = match completion.outcome {
                    Ok(ActionEffect::View(_)) | Ok(ActionEffect::Navigate { .. }) => continue,
                    Ok(ActionEffect::Typed(_)) => "Typed command finished".into(),
                    Ok(ActionEffect::Completed) => format!(
                        "Action completed: {} / {}",
                        completion.plugin.0,
                        completion
                            .action_id
                            .as_ref()
                            .map_or("default callback", |action| action.0.as_str())
                    ),
                    // The action did not finish, it took over the window. The
                    // launcher stays open and the plugin starts drawing; a
                    // dismissal here would close the surface it just asked
                    // for.
                    Ok(ActionEffect::ShowPage { page_id }) => {
                        match open_plugin_page(
                            &mut search,
                            &mut view_model,
                            &mut web_page,
                            &completion.plugin,
                            &page_id,
                            page_window,
                        &applied_appearance) {
                            Ok(()) => continue,
                            Err(error) => {
                                format!("Page failed ({} / {page_id}): {error}", completion.plugin.0)
                            }
                        }
                    }
                    Err(error) => format!(
                        "Action failed ({} / {}): {error}",
                        completion.plugin.0,
                        completion
                            .action_id
                            .as_ref()
                            .map_or("default callback", |action| action.0.as_str())
                    ),
                };
                report_status(&mut view_model, message);
            }
            if let Some(surface) = view_model.standard_surface() {
                let pending = view_model.view().and_then(|(view, _)| {
                    pending_standard_refresh(&view_requests, &surface.owner, surface.producer, view)
                });
                if search.retire_unavailable_view(&surface.owner, &surface.context, surface.producer, pending) {
                    view_model.standard_unavailable();
                }
            }
            // A page answers on its own thread like any other provider, so its
            // finished frames are folded in here rather than on the keystroke
            // that caused them. `poll_page` yields at most one update a turn.
            if let Some(update) = search.poll_page() {
                if update.closed {
                    web_page.close("plugin page closed");
                    if let Some(reason) = update.failure {
                        if let Some(page) = view_model.page() {
                            let route = crikey_ui::NavigationRoute::CustomPage {
                                plugin: page.plugin.clone(),
                                page_id: page.page_id.clone(),
                                title: page.plugin_name.clone(),
                            };
                            view_model.page_reopen_failed(route, reason);
                        } else {
                            view_model.set_navigation_notice(format!("Page unavailable: {reason}"));
                        }
                    } else {
                        view_model.close_page();
                    }
                } else {
                    let owner = search.page_owner().map(|(plugin, _)| plugin);
                    let frame = Arc::new(update.frame);
                    let declaration = frame.web.clone();
                    let publication = admit_page_frame(&mut search, &mut view_model, &mut web_page, frame);
                    if publication == crikey_ui::PageUpdate::Published {
                        match (owner, declaration) {
                            (Some(plugin), Some(declaration)) => {
                                if let Err(error) =
                                    web_page.declare(&search, &mut view_model, &plugin, &declaration)
                                {
                                    page_failure_status = Some(close_failed_web_page(
                                        &mut web_page,
                                        &mut search,
                                        &mut view_model,
                                        error,
                                    ));
                                }
                            }
                            (Some(_), None) => {
                                web_page.close("page switched to a display list");
                            }
                            (None, _) => {
                                page_failure_status = Some(close_failed_web_page(
                                    &mut web_page,
                                    &mut search,
                                    &mut view_model,
                                    "the page owner disappeared before its frame was admitted".to_owned(),
                                ));
                            }
                        }
                    }
                }
            }
            #[cfg(target_os = "linux")]
            {
                let mut web_failure = None;
                for notice in web_page.poll() {
                    match notice {
                        WebHostNotice::Frame(frame) => {
                            view_model.update_web_frame(frame);
                        }
                        WebHostNotice::Caret {
                            surface_id,
                            x,
                            y,
                            width,
                            height,
                        } => {
                            view_model.update_web_caret_area(surface_id, x, y, width, height);
                        }
                        WebHostNotice::Fatal { surface_id, message } => {
                            view_model.clear_web_frame(surface_id);
                            web_failure = Some(message);
                        }
                    }
                }
                if let Some(message) = web_failure {
                    page_failure_status = Some(close_failed_web_page(
                        &mut web_page,
                        &mut search,
                        &mut view_model,
                        message,
                    ));
                }
            }
            // into the retained view model, so a later navigation keystroke
            // keeps them. `publish` refuses a superseded or retired generation,
            // so a late answer can never land under a newer one.
            if let Some(outcome) = legacy_driver.take_outcome().filter(|_| closed_epoch.is_none()) {
                retained.absorb(
                    outcome.generation,
                    RowSource::Legacy,
                    &outcome.rows,
                    outcome.pending_plugins,
                );
                publish_projected_rows(&search, &retained, &mut view_model, outcome.generation);
                command_projection_dirty = true;
            }
            // Each supervisor returns only its own suggestions. The host keeps
            // the canonical ranked answer and all other providers' rows.
            if let Some(outcome) = modern_driver.take_outcome().filter(|_| closed_epoch.is_none()) {
                retained.absorb(
                    outcome.generation,
                    RowSource::Modern,
                    &outcome.rows,
                    outcome.pending_plugins,
                );
                publish_projected_rows(&search, &retained, &mut view_model, outcome.generation);
                command_projection_dirty = true;
            }
            // Native rows are folded independently, preserving both existing
            // provider groups and stale-generation rejection.
            if let Some(outcome) = native_driver.take_outcome().filter(|_| closed_epoch.is_none()) {
                retained.absorb(
                    outcome.generation,
                    RowSource::Native,
                    &outcome.rows,
                    outcome.pending_plugins,
                );
                publish_projected_rows(&search, &retained, &mut view_model, outcome.generation);
                command_projection_dirty = true;
            }
            // File items are ranked in, not appended: the search ran on the
            // driver's worker thread, so its answer arrives on some later turn
            // of this loop — under the generation that asked for it or not at
            // all — and is scored against the catalog here before anything is
            // published. The clock is what lets the driver answer for a worker
            // that never will: it accepted the generation this source was
            // marked pending for, so it, and not this loop, owes the outcome
            // that settles it.
            let file_now = u64::try_from(query_clock.elapsed().as_millis()).unwrap_or(u64::MAX);
            if let Some(outcome) = file_driver.take_outcome(file_now) {
                let generation = outcome.generation;
                absorb_file_items(&mut search, &mut retained, &file_owner, outcome);
                publish_projected_rows(&search, &retained, &mut view_model, generation);
                command_projection_dirty = true;
            }
            // Catalog outcomes use the same SearchService instance/owner
            // publication edge as persisted slices. Obsolete and failed
            // results are observable but can never replace live state.
            for result in legacy_driver.take_catalog_results() {
                match result {
                    crikey_app::CatalogBuildResult::Complete(build) if closed_epoch.is_none() => {
                        match accept_catalog_build(&mut search, build, &mut ordinary_catalog_state) {
                            Ok(_) => catalog_query_refresh = true,
                            Err(error) => eprintln!("crikey: legacy catalog publication refused: {error}"),
                        }
                    }
                    crikey_app::CatalogBuildResult::Failed { reason, .. } => {
                        eprintln!("crikey: legacy catalog build failed: {reason}");
                    }
                    crikey_app::CatalogBuildResult::Obsolete(_) => {}
                    crikey_app::CatalogBuildResult::Complete(_) => {}
                }
            }
            for result in modern_driver.take_catalog_results() {
                match result {
                    crikey_app::CatalogBuildResult::Complete(build) if closed_epoch.is_none() => {
                        match accept_catalog_build(&mut search, build, &mut ordinary_catalog_state) {
                            Ok(_) => catalog_query_refresh = true,
                            Err(error) => eprintln!("crikey: modern catalog publication refused: {error}"),
                        }
                    }
                    crikey_app::CatalogBuildResult::Failed { reason, .. } => {
                        eprintln!("crikey: modern catalog build failed: {reason}");
                    }
                    crikey_app::CatalogBuildResult::Obsolete(_) => {}
                    crikey_app::CatalogBuildResult::Complete(_) => {}
                }
            }
            for result in native_driver.take_catalog_results() {
                match result {
                    crikey_app::CatalogBuildResult::Complete(build) if closed_epoch.is_none() => {
                        match accept_catalog_build(&mut search, build, &mut ordinary_catalog_state) {
                            Ok(_) => catalog_query_refresh = true,
                            Err(error) => eprintln!("crikey: native catalog publication refused: {error}"),
                        }
                    }
                    crikey_app::CatalogBuildResult::Failed { reason, .. } => {
                        eprintln!("crikey: native catalog build failed: {reason}");
                    }
                    crikey_app::CatalogBuildResult::Obsolete(_) => {}
                    crikey_app::CatalogBuildResult::Complete(_) => {}
                }
            }
            let registry_before = search.command_snapshot().revision;
            if let Some(configuration) = configuration.as_ref() {
                let disabled = DisabledPlugins::from_ids(configuration.store.disabled_plugins());
                for owner in native_driver.plugins().into_iter().chain(modern_driver.plugins()) {
                    if let Err(error) = search.set_command_owner_enabled(&owner, closed_epoch.is_none() && !disabled.blocks(&owner)) {
                        eprintln!("crikey: command owner policy intake refused: {error:?}");
                    }
                    if disabled.blocks(&owner) {
                        for request in pending_command_learning
                            .keys()
                            .chain(pending_typed_items.keys())
                            .filter(|request| request.plugin == owner)
                        {
                            search.cancel_action(request);
                        }
                    }
                }
            }
            for owner in native_driver.plugins() {
                if let Some(snapshot) = native_driver.command_snapshot(&owner) {
                    if let Err(error) = search.intake_native_commands(&snapshot) {
                        eprintln!("crikey: native command intake refused: {error:?}");
                    }
                }
            }
            let snapshot = modern_driver.command_snapshot();
            if let Err(error) = search.intake_modern_commands(&snapshot) {
                eprintln!("crikey: modern command intake refused: {error:?}");
            }
            command_projection_dirty |= registry_before != search.command_snapshot().revision;
            let registry = search.command_snapshot();
            let preferences = search.command_preferences_snapshot();
            let activation = crikey_app::launcher_settings::configured_hotkey(configuration.as_ref().map(|config| &config.store));
            hotkey_inputs.reconcile(
                &hotkeys,
                &registry,
                &preferences,
                activation,
                hotkey_authoritative,
            );
            // Retain recovery until this turn's native command and residency
            // disposition have settled. A refusal can arrive on CloseRequested
            // itself, while the native session still reports visible.
            let mut hotkey_recovery = None;
            if let Some(report) = hotkeys.take_report() {
                for (owner, status) in &report.bindings {
                    if let Some(problem) = &status.problem {
                        let message = format!(
                            "Shortcut {owner:?}: desired {:?}, active {:?}: {problem:?}",
                            status.requested, status.active
                        );
                        eprintln!("crikey: {message}");
                        if *owner == crikey_app::BindingOwner::Launcher && status.active.is_none() {
                            hotkey_recovery = Some(status.clone());
                        }
                        view_model.set_navigation_notice(message);
                    }
                }
                let mut rows = crikey_app::launcher_settings::rows(configuration.as_ref().map(|config| &config.store));
                if let Some(row) = rows
                    .iter_mut()
                    .find(|row| row.key == crikey_config::KEY_ACTIVATION_HOTKEY)
                {
                    row.label = format!(
                        "Activation hotkey · active: {}",
                        report
                            .bindings
                            .get(&crikey_app::BindingOwner::Launcher)
                            .and_then(|status| status.active.as_deref())
                            .unwrap_or("none")
                    );
                }
                view_model.set_settings(rows);
                settings_management.panel.activation = report.bindings.get(&crikey_app::BindingOwner::Launcher)
                    .and_then(|status| status.active.as_deref()).unwrap_or("none").into();
                hotkey_report = report;
                navigation_dirty = true;
                command_management_revision = None;
            }
            if navigation_dirty {
                navigation_dirty = false;
                let (applied, mut diagnostics) = project_applied_navigation(&hotkey_report, &applied_navigation);
                if let Err(error) = render_handle.set_navigation(applied) {
                    diagnostics.push(format!("Navigation retained: {error}"));
                }
                view_model.set_interface_diagnostic(crikey_ui::InterfaceDiagnosticSource::Shortcuts,
                    (!diagnostics.is_empty()).then(|| diagnostics.join("; ")));
            }
            revalidate_root_inline_arguments(&search, &mut view_model);
            let mut shortcut_root_query = None;
            for receipt in hotkey_receipts {
                let Some(dispatch) = hotkeys.resolve_event(&receipt, &registry, &preferences) else {
                    continue;
                };
                if view_model.shortcut_capture().is_some() && render_handle.is_visible() {
                    view_model.apply(crikey_ui::UiCommand::RecordShortcut(receipt.accelerator().into()));
                    continue;
                }
                hotkey_intent = hotkey_intent.checked_add(1).expect("shortcut intent exhausted");
                retained.explicit_input = None;
                shortcut_root_query = None;
                let typed_reference = match &dispatch {
                    crikey_app::HotkeyDispatch::OpenInput { reference }
                    | crikey_app::HotkeyDispatch::Execute { reference } => Some(reference),
                    crikey_app::HotkeyDispatch::Launcher => None,
                };
                if let Some(reference) = typed_reference {
                    if let Ok(Some(binding)) = search.root_command_binding(reference, registry.revision) {
                        let hidden = !render_handle.is_visible();
                        shortcut_root_query = open_typed_shortcut_input(
                            &mut search, &mut view_model, &mut web_page, &mut retained,
                            (reference, registry.revision), &binding, !hidden,
                        );
                        if shortcut_root_query.is_some()
                            && hidden && render_handle.request_activation().is_ok()
                        {
                            prepared_activation = true;
                        }
                        continue;
                    }
                }
                match dispatch {
                    crikey_app::HotkeyDispatch::Launcher => {
                        let _ = render_handle.request_toggle();
                    }
                    crikey_app::HotkeyDispatch::OpenInput { reference } => {
                        let hidden = !render_handle.is_visible();
                        shortcut_root_query = open_shortcut_input(
                            &mut search,
                            &mut view_model,
                            &mut web_page,
                            &mut retained,
                            &reference,
                            !hidden,
                        );
                        if hidden && render_handle.request_activation().is_ok() {
                            prepared_activation = true;
                        }
                    }
                    crikey_app::HotkeyDispatch::Execute { reference } => {
                        match search.invoke_command(&reference, None, registry.revision) {
                            Ok(crikey_app::CommandSubmission::Host(
                                crikey_core::HostCommand::OpenSettings,
                            )) => {
                                if !render_handle.is_visible() {
                                    activate_launcher_session(&mut search, &mut view_model, &mut web_page);
                                    if render_handle.request_activation().is_ok() {
                                        prepared_activation = true;
                                    }
                                }
                                if !open_shortcut_settings(&mut search, &mut view_model, &mut web_page) {
                                    continue;
                                }
                                if let Err(message) = publish_learning(
                                    command_history::Learning::Host(reference, history_clock.advance()),
                                    &mut search,
                                    &history_writer,
                                    ranking_reset_pending,
                                    &mut deferred_learning,
                                ) {
                                    view_model.set_navigation_notice(message);
                                }
                            }
                            Ok(crikey_app::CommandSubmission::Action {
                                receipt,
                                mut learning,
                            }) => {
                                // A process shortcut has no root-query affinity or argument text.
                                learning.query = None;
                                previews.retire_for_foreground(&mut view_model, &reference.provider_id);
                                if let ActionSubmission::Pending(id) = receipt.submission {
                                    pending_command_learning.insert(id.clone(), learning);
                                    hotkey_presentations.insert(id, hotkey_intent);
                                } else if let Err(message) = publish_learning(
                                    command_history::Learning::Command(learning, history_clock.advance()),
                                    &mut search,
                                    &history_writer,
                                    ranking_reset_pending,
                                    &mut deferred_learning,
                                ) {
                                    view_model.set_navigation_notice(message);
                                }
                            }
                            Err(error) => {
                                eprintln!("crikey: shortcut command refused: {error}");
                                if render_handle.is_visible() {
                                    view_model.set_navigation_notice(error.to_string());
                                }
                            }
                        }
                    }
                }
            }
            // A plugin at its declared `[concurrency]` limit is throttled, not
            // broken, and the two are indistinguishable from the outside
            // (spec 13.5, 24.3). Reporting the per-kind counters as they grow
            // is what lets an operator raise the right budget.
            for report in [
                legacy_driver.health_report(),
                modern_driver.health_report(),
                native_driver.health_report(),
            ] {
                report_concurrency_refusals(&mut reported_refusals, report);
            }

            let mut root_submission = None;
            let (mut command_session, effect) = match event {
                NativeLauncherEvent::Activated => {
                    // A rapid off/on hotkey pair may supersede the queued
                    // dismissal. Reset the old session before opening the new
                    // one so its query and rows cannot cross the boundary.
                    if !prepared_activation {
                        retained.explicit_input = None;
                    }
                    finish_launcher_activation(
                        &mut search,
                        &mut view_model,
                        &mut web_page,
                        &mut prepared_activation,
                    );
                    // A new session searches from cold. Within one burst of
                    // typing the filesystem is effectively still, but between
                    // two sessions the user has had time to create the file
                    // they are about to look for.
                    file_driver.invalidate_cache();
                    (None, None)
                }
                NativeLauncherEvent::Command { session, command } => {
                    match &command {
                        crikey_ui::UiCommand::StandardDoubleClick { .. } => standard_activation_session = Some(session),
                        crikey_ui::UiCommand::SetLogicalScroll { .. } => {}
                        _ => standard_activation_session = None,
                    }
                    if matches!(&command, crikey_ui::UiCommand::ExecuteDefault) {
                        root_submission = view_model
                            .submitted_root_query()
                            .map(|(query, _, _)| query)
                            .or_else(|| view_model.submitted_command_query())
                            .map(str::to_owned);
                    }
                    let effect =
                        apply_native_command(&mut view_model, &mut retained, &mut hotkey_intent, command);
                    (Some(session), effect)
                }
                NativeLauncherEvent::TypedInput { session, submission } => {
                    if render_handle.is_visible_session(session)
                        && view_model.accepts_typed_draft(
                            submission.revision,
                            submission.draft_revision,
                            submission.view,
                            submission.generation,
                        )
                    {
                        if let Some(surface) = view_model.standard_surface().cloned() {
                            if let Some(input) = view_model.inline_arguments() {
                                let executable = input.executable.clone();
                                match search.submit_view_typed(&surface.owner, &surface.context, &view_model.standard_host_state(), &executable, submission.values) {
                                    Ok(id) => {
                                        action_activity.insert(id.clone(), hotkey_intent);
                                        view_actions.insert(id.clone());
                                        typed_requests.insert(id, (submission.revision, submission.draft_revision, submission.view, submission.generation));
                                    }
                                    Err(_) => view_model.inline_arguments_completed(submission.revision, submission.draft_revision,
                                        crikey_core::structured_arguments::SubmissionOutcome::Failed(crikey_core::structured_arguments::SubmissionFailureCode::Unavailable)),
                                }
                            }
                        } else if let Some(binding) = view_model
                            .inline_arguments()
                            .and_then(|input| search.root_inline_binding(input))
                        {
                            let command = view_model.inline_arguments().and_then(|input| {
                                input.command.as_ref().map(|(reference, _)| reference.clone())
                            });
                            match search.submit_root_typed(&binding, submission.values) {
                                Ok(crikey_app::TypedActionReceipt { receipt, item }) => {
                                    if let Some(reference) = command {
                                        pending_command_learning.insert(
                                            receipt.request_id.clone(),
                                            crikey_app::CommandLearning {
                                                reference,
                                                item,
                                                query: None,
                                            },
                                        );
                                    } else {
                                        pending_typed_items.insert(receipt.request_id.clone(), item);
                                    }
                                    action_activity.insert(receipt.request_id.clone(), hotkey_intent);
                                    typed_requests.insert(
                                        receipt.request_id,
                                        (
                                            submission.revision,
                                            submission.draft_revision,
                                            submission.view,
                                            submission.generation,
                                        ),
                                    );
                                    previews.retire_for_foreground(
                                        &mut view_model,
                                        &binding.executable.target.owner,
                                    );
                                }
                                Err(_) => view_model.inline_arguments_completed(
                                    submission.revision,
                                    submission.draft_revision,
                                    crikey_core::structured_arguments::SubmissionOutcome::Failed(
                                        crikey_core::structured_arguments::SubmissionFailureCode::Unavailable,
                                    ),
                                ),
                            }
                        } else {
                            view_model.inline_arguments_completed(
                                submission.revision,
                                submission.draft_revision,
                                crikey_core::structured_arguments::SubmissionOutcome::Failed(
                                    crikey_core::structured_arguments::SubmissionFailureCode::Unavailable,
                                ),
                            );
                        }
                    }
                    (Some(session), None)
                }
                // The wake that brought this turn about. Everything it asks
                // for — draining the drivers and republishing — happened
                // above, before the match, exactly as it does for every other
                // event; there is no command and no effect.
                NativeLauncherEvent::AppearanceChanged(appearance) => {
                    applied_appearance = appearance;
                    if let Some(identity) = search.page_session_id() {
                        if let Err(error) = search.update_page_palette(identity, appearance.page_palette()) {
                            view_model.set_navigation_notice(format!("Page palette update refused: {error}"));
                        }
                    }
                    (None, None)
                }
                NativeLauncherEvent::ProviderAnswer => (None, None),
                NativeLauncherEvent::ActionCompletion => (None, None),
            };

            let effect = effect.or_else(|| {
                let session = standard_activation_session?;
                if !render_handle.is_visible_session(session) {
                    return None;
                }
                let effect = view_model.take_standard_activation();
                if effect.is_some() {
                    command_session = Some(session);
                    standard_activation_session = None;
                }
                effect
            });

            // Read before the match consumes the effect: the window and the
            // process are one decision made in one place, so no arm can grow
            // its own private answer to "does this end the launcher".
            let mut disposition = effect.as_ref().and_then(settings::residency);
            // Leaving a covered root retires its old publications. Re-enter it
            // through ordinary query dispatch, after the page lifecycle effect
            // has run, and never duplicate a query already requested this turn.
            let open_shortcut_input = shortcut_root_query.is_some();
            let mut effect = effect.or_else(|| shortcut_root_query.map(UiEffect::Query));
            let mut registry_query_refresh =
                catalog_query_refresh || command_projection_revision != search.command_snapshot().revision;
            let mut input_commands = Vec::new().into_iter();
            let mut input_continuation = None;
            loop {
                if closed_epoch.is_some() && effect.as_ref().is_some_and(|effect| settings::closed_runtime_effect(effect, &runtime_owners)) {
                    view_model.set_navigation_notice("Third-party runtime admission is closed until next launch".into());
                    effect = None;
                }
                if let Some(next) = effect.as_ref().and_then(settings::residency) {
                    disposition = Some(next);
                }
                match effect {
                    Some(UiEffect::ManageSettings(request)) => {
                        if let Some((view, crikey_ui::ViewKind::Settings)) = view_model.view() {
                            settings_management.request(request, view, &preference_worker, package_jobs.as_ref());
                        }
                    }
                    Some(UiEffect::OpenStandardLink { owner, context, url }) => {
                        if search.open_view_url(&owner, &context, &view_model.standard_host_state(), &url).is_err() {
                            view_model.set_navigation_notice("Link unavailable".into());
                        }
                    }
                    Some(UiEffect::RefreshStandard(reason)) => {
                        if let Some((view, _)) = view_model.view() {
                            if !coalesce_standard_refresh(&view_requests, &mut latest_view_refresh, view, reason) {
                                if let Some(request) = view_model.standard_refresh_request(reason) {
                                    begin_standard_refresh(&search, &mut view_model, &mut view_requests, hotkey_intent, request);
                                }
                            }
                        }
                    }
                    Some(UiEffect::ExecuteStandard { owner, context, executable }) => {
                        match search.submit_view_action(&owner, &context, &view_model.standard_host_state(), &executable, None) {
                            Ok(id) => {
                                action_activity.insert(id.clone(), hotkey_intent);
                                view_actions.insert(id.clone());
                                action_origins.insert(id, view_model.view().map(|(view, _)| view).zip(command_session));
                            }
                            Err(_) => view_model.set_navigation_notice("View action unavailable".into()),
                        }
                    }
                    Some(UiEffect::RecallQuery) => {
                        view_model.set_query_recall(query_history.snapshot());
                    }
                    Some(UiEffect::ClearQueryHistory) => {
                        if let Err(error) = query_history.clear() {
                            let message = format!("Query history clear failed: {error}");
                            eprintln!("crikey: {message}");
                            view_model.set_navigation_notice(message);
                        }
                    }
                    Some(UiEffect::InputBatch {
                        continuation,
                        commands,
                    }) => {
                        // This entire editor prefix/key pair runs in this one
                        // callback. Foreign completions are polled only above,
                        // never between its ordinary reducer/host-effect steps.
                        input_commands = commands.into_iter();
                        input_continuation = continuation;
                    }
                    Some(UiEffect::OpenPreviewLink { target, url }) => {
                        if let Err(reason) = previews.open_link(&target, &url, &search) {
                            view_model
                                .publish_preview(&target.selection, crikey_ui::PreviewStatus::Error(reason));
                        }
                    }
                    Some(UiEffect::Query(raw)) => {
                        registry_query_refresh = false;
                        catalog_query_refresh = false;
                        // Both ranking inputs are refreshed immediately before the
                        // query is scored, because both describe the moment the
                        // user typed: recency is measured from now, and the
                        // foreground application is whatever they were working in
                        // when they reached for the launcher. Reading either once
                        // at startup would freeze it for the life of the process.
                        search.set_history_time(history_clock.advance());
                        search.refresh_foreground_category();
                        let now = u64::try_from(query_clock.elapsed().as_millis()).unwrap_or(u64::MAX);
                        if let Ok((generation, catalog_result)) = admit_root_query(
                            &mut search,
                            &mut query_pipeline,
                            &owner,
                            &mut view_model,
                            &mut retained,
                            &raw,
                            now,
                        ) {
                            active_root_query = raw.clone();
                            command_projection_dirty = true;
                            retained.set_calculated(generation, calculator.rows(generation, &raw));
                            ordinary_catalog_state = if search.last_query_stats().matches_found == 0 {
                                crikey_app::OrdinaryProviderState::Empty
                            } else {
                                crikey_app::OrdinaryProviderState::Matches
                            };
                            // Dispatch never depends on synchronous intake succeeding.
                            // These workers owe independent answers for this generation.
                            // Never feed canonical catalog rows back through a
                            // provider outcome: catalog ownership overlaps with
                            // suggestion ownership, but these are distinct inputs.
                            let scope = view_model
                                .selected_scope()
                                .map(crikey_app::root_scope_from_identity);
                            let legacy_outstanding = scope.is_none() && legacy_driver.has_plugins();
                            if scope.is_none() {
                                legacy_driver.submit(generation, &raw, now, Vec::new(), false, 0);
                            } else {
                                legacy_driver.retire_query(generation);
                            }
                            let provider_query = ProviderQueryContext {
                                generation,
                                text: &raw,
                                now,
                                selected: 0,
                            };
                            let (modern_outstanding, native_outstanding) = submit_root_providers(
                                &modern_driver,
                                &native_driver,
                                provider_query,
                                scope.clone(),
                            );
                            let files_outstanding = scope.is_none()
                                && !raw.trim().is_empty()
                                && file_driver.submit(generation, &raw, now);
                            retained.mark_pending(generation, RowSource::Legacy, legacy_outstanding);
                            retained.mark_pending(generation, RowSource::Native, native_outstanding);
                            retained.mark_pending(generation, RowSource::Modern, modern_outstanding);
                            retained.mark_pending(generation, RowSource::Files, files_outstanding);
                            publish_root_rows(
                                &search,
                                configuration.as_ref().map(|configuration| &configuration.store),
                                &mut retained,
                                &mut view_model,
                                generation,
                                &raw,
                                None,
                            );
                            if let Err(error) = catalog_result {
                                ordinary_catalog_state = crikey_app::OrdinaryProviderState::Failed;
                                report_status(
                                    &mut view_model,
                                    format!("Application catalog intake failed: {error}"),
                                );
                            }
                        }
                    }
                    // Hiding is the shared disposition below; the arm itself has
                    // nothing left to do.
                    Some(UiEffect::Dismissed) => {
                        // The window is going away, so the surface is too. Without
                        // this the plugin keeps a page session alive for a screen
                        // nobody is looking at, and goes on being asked to draw it
                        // (spec 32.10). `close_page` is inert when none is open.
                        web_page.close("launcher was dismissed");
                        search.close_page();
                    }
                    Some(UiEffect::Quit) => {
                        web_page.close("launcher is quitting");
                        for failure in hotkeys.shutdown() {
                            eprintln!(
                                "crikey: shortcut cleanup {}: {}",
                                failure.accelerator, failure.error
                            );
                        }
                    }
                    Some(UiEffect::Execute { .. })
                    | Some(UiEffect::ExecuteActionless { .. })
                    | Some(UiEffect::InvokeCommand { .. })
                        if ranking_reset_pending =>
                    {
                        view_model.set_navigation_notice(
                            "Ranking reset is pending; invoke again after it finishes".into(),
                        );
                    }
                    Some(UiEffect::ExecuteActionless {
                        owner,
                        item,
                        view,
                        generation,
                    }) => {
                        if view_model.view() == Some((view, crikey_ui::ViewKind::RootList))
                            && retained.generation() == Some(generation)
                        {
                            if let Some(binding) = search.root_result_binding(
                                &owner,
                                &item,
                                None,
                                view_model
                                    .selected_preview_row()
                                    .and_then(|row| row.source.as_ref()),
                            ) {
                                open_typed_input(&mut view_model, &binding, None);
                            } else if let Some(source) = search.root_actionless_source(&owner, &item,
                                view_model.selected_preview_row().and_then(|row| row.source.as_ref())) {
                                match search.submit_root_actionless(&owner, &item, &source) {
                                    Ok(id) => {
                                        action_activity.insert(id.clone(), hotkey_intent);
                                        action_origins.insert(id, view_model.view().map(|(view, _)| view).zip(command_session));
                                    }
                                    Err(_) => view_model.set_navigation_notice("Action unavailable".into()),
                                }
                            }
                        }
                    }
                    Some(UiEffect::InvokeCommand {
                        reference,
                        argument,
                        registry_revision,
                        view,
                        generation,
                        query,
                    }) => {
                        if !root_command_is_current(
                            &view_model,
                            &retained,
                            catalog_query_refresh,
                            view,
                            generation,
                            &query,
                            &active_root_query,
                        ) {
                            view_model
                                .set_navigation_notice("Command selection changed; refresh and retry".into());
                        } else if let Ok(Some(binding)) =
                            search.root_command_binding(&reference, registry_revision)
                        {
                            if argument.is_some() {
                                view_model.set_navigation_notice(
                                    "Structured commands do not accept literal arguments".into(),
                                );
                            } else {
                                open_typed_input(
                                    &mut view_model,
                                    &binding,
                                    Some((reference.clone(), registry_revision)),
                                );
                            }
                        } else {
                            match search.invoke_command(&reference, argument.as_deref(), registry_revision) {
                                Ok(crikey_app::CommandSubmission::Host(
                                    crikey_core::HostCommand::OpenSettings,
                                )) => {
                                    if let Some(notice) = command_failure_notice.take() {
                                        view_model.clear_navigation_notice(notice);
                                    }
                                    web_page.close("command opened settings");
                                    search.close_page();
                                    view_model.open_settings(None);
                                    let learning =
                                        command_history::Learning::Host(reference, history_clock.advance());
                                    command_projection_dirty = true;
                                    if let Err(message) = publish_learning(
                                        learning,
                                        &mut search,
                                        &history_writer,
                                        ranking_reset_pending,
                                        &mut deferred_learning,
                                    ) {
                                        view_model.set_navigation_notice(message);
                                    }
                                }
                                Ok(crikey_app::CommandSubmission::Action { receipt, learning }) => {
                                    if let Some(notice) = command_failure_notice.take() {
                                        view_model.clear_navigation_notice(notice);
                                    }
                                    previews.retire_for_foreground(&mut view_model, &reference.provider_id);
                                    if argument.is_none() && receipt.query_history_allowed {
                                        if let Some(query) = root_submission.as_deref() {
                                            if let Err(error) = query_history.record_submitted(query) {
                                                eprintln!("crikey: query history: {error}");
                                            }
                                        }
                                    }
                                    match receipt.submission {
                                        ActionSubmission::Completed => {
                                            let learning = command_history::Learning::Command(
                                                learning,
                                                history_clock.advance(),
                                            );
                                            command_projection_dirty = true;
                                            if let Err(message) = publish_learning(
                                                learning,
                                                &mut search,
                                                &history_writer,
                                                ranking_reset_pending,
                                                &mut deferred_learning,
                                            ) {
                                                view_model.set_navigation_notice(message);
                                            }
                                            view_model.dismiss();
                                            if let Some(session) = command_session {
                                                let _ = render_handle.request_hide_session(session);
                                            }
                                        }
                                        ActionSubmission::Pending(request_id) => {
                                            action_activity.insert(request_id.clone(), hotkey_intent);
                                            pending_command_learning.insert(request_id.clone(), learning);
                                            action_origins.insert(
                                                request_id.clone(),
                                                view_model.view().map(|(view, _)| view).zip(command_session),
                                            );
                                            report_status(
                                                &mut view_model,
                                                format!("Command pending (request {})", request_id.sequence),
                                            );
                                        }
                                    }
                                }
                                Err(error) => {
                                    command_failure_notice = view_model.publish_navigation_notice(format!(
                                        "Command {} / {} was not invoked: {error}",
                                        reference.provider_id.0, reference.command_id
                                    ));
                                }
                            }
                        }
                    }
                    Some(UiEffect::MutateCommandPreferences {
                        request_id,
                        reference,
                        expected_revision,
                        edit,
                    }) => {
                        let snapshot = search.command_preferences_snapshot();
                        let failed = crikey_ui::CommandPreferenceEditOutcome {
                            request_id,
                            reference: reference.clone(),
                            edit: edit.clone(),
                            status: crikey_ui::SettingEditStatus::Failed,
                        };
                        let result = if snapshot.revision != expected_revision {
                            Err("Command preferences changed; refresh and retry this edit".to_owned())
                        } else if matches!(edit, crikey_ui::CommandPreferenceEdit::Fallback(true))
                            && search
                                .root_command_binding(&reference, search.command_snapshot().revision)
                                .ok()
                                .flatten()
                                .is_some()
                        {
                            Err("Typed commands cannot be enrolled as literal text fallbacks".to_owned())
                        } else {
                            configuration
                                .as_ref()
                                .ok_or_else(|| {
                                    "Configuration authority unavailable; command preferences were not saved"
                                        .to_owned()
                                })
                                .and_then(|configuration| {
                                    preference_worker
                                        .submit_mutation(command_preferences::MutationRequest {
                                            request_id,
                                            config: configuration.store.clone(),
                                            registry: search.command_snapshot(),
                                            expected_revision,
                                            reference,
                                            edit,
                                            session: false,
                                        })
                                        .map_err(|(_, message)| message)
                                })
                        };
                        if let Err(message) = result {
                            view_model.command_edit_completed(failed);
                            view_model.set_navigation_notice(message);
                        }
                    }
                    Some(UiEffect::ResetCommandRanking {
                        reference,
                        registry_revision,
                    }) => {
                        let result = if ranking_reset_pending {
                            Err("A ranking reset is already pending".to_owned())
                        } else {
                            search
                                .command_ranking_target(&reference, registry_revision)
                                .map_err(|error| error.to_string())
                                .and_then(|(owner, item)| {
                                    history_writer.reset(search.selection_history_snapshot(), owner, item)
                                })
                        };
                        match result {
                            Ok(()) => {
                                // New execution admission stays closed until
                                // acknowledgment, bounding deferred successes
                                // by these already admitted exact request IDs.
                                deferred_learning.reserve(
                                    pending_command_learning
                                        .len()
                                        .saturating_add(pending_ordinary_learning.len())
                                        .saturating_add(pending_typed_items.len()),
                                );
                                ranking_reset_pending = true;
                                search.set_history_reset_pending(true);
                            }
                            Err(message) => view_model.set_navigation_notice(message),
                        }
                    }
                    Some(UiEffect::SetSetting {
                        request_id,
                        key,
                        value,
                    }) => {
                        if let Some(configuration) = configuration.as_ref() {
                            if let Err((outcome, message)) = preference_worker.submit_setting(
                                request_id,
                                configuration.store.clone(),
                                key,
                                value,
                            ) {
                                view_model.setting_edit_completed(outcome);
                                view_model.set_navigation_notice(message);
                            }
                        } else {
                            view_model.setting_edit_completed(crikey_ui::SettingEditOutcome {
                                request_id,
                                key,
                                value,
                                status: crikey_ui::SettingEditStatus::Failed,
                            });
                            view_model.set_navigation_notice(
                                "Configuration authority unavailable; setting was not saved".into(),
                            );
                        }
                    }
                    Some(UiEffect::PageInput(input)) => {
                        // A page that has stopped answering is reported once, on
                        // the input that discovered it, rather than leaving the
                        // user pressing keys at a surface nobody owns.
                        if let Err(error) = search.send_page_input(input) {
                            page_failure_status = Some(close_failed_web_page(
                                &mut web_page,
                                &mut search,
                                &mut view_model,
                                error.to_string(),
                            ));
                        }
                    }
                    #[cfg(target_os = "linux")]
                    Some(UiEffect::WebInput(input)) => {
                        if let Err(error) = web_page.send_input(input) {
                            page_failure_status = Some(close_failed_web_page(
                                &mut web_page,
                                &mut search,
                                &mut view_model,
                                error,
                            ));
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    Some(UiEffect::WebInput(_)) => {}
                    #[cfg(target_os = "linux")]
                    Some(UiEffect::WebIme(event)) => {
                        if let Err(error) = web_page.send_ime(event) {
                            page_failure_status = Some(close_failed_web_page(
                                &mut web_page,
                                &mut search,
                                &mut view_model,
                                error,
                            ));
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    Some(UiEffect::WebIme(_)) => {}
                    Some(UiEffect::ResizePage { width, height }) => {
                        search.resize_page(width, height);
                        #[cfg(target_os = "linux")]
                        if let Err(error) = web_page.resize(width, height) {
                            page_failure_status = Some(close_failed_web_page(
                                &mut web_page,
                                &mut search,
                                &mut view_model,
                                error,
                            ));
                        }
                    }
                    Some(UiEffect::ClosePage) => {
                        // The model has already forgotten the page; this is what
                        // tells the plugin, and it runs even when the model had
                        // nothing open so a session can never outlive its surface.
                        web_page.close("page was closed");
                        search.close_page();
                    }
                    Some(UiEffect::Execute { owner, item, action }) => {
                        // A calculated row is resolved first and settled entirely
                        // here. Its value never entered the catalog and copying it
                        // is not one of the three host-mediated catalog actions, so
                        // neither `execute` nor `execute_host_action` could do
                        // anything but refuse it; the calculator owns the clipboard
                        // capability and makes the call itself.
                        let calculated = retained
                            .generation()
                            .filter(|_| {
                                owner.0 == calculator::CALCULATOR_PLUGIN
                                    && action.0 == "crikey.calculator.copy"
                            })
                            .and_then(|generation| calculator.resolve(generation, &item))
                            .map(str::to_owned);
                        if let Some(binding) = search.root_result_binding(
                            &owner,
                            &item,
                            Some(&action),
                            view_model
                                .selected_preview_row()
                                .and_then(|row| row.source.as_ref()),
                        ) {
                            open_typed_input(&mut view_model, &binding, None);
                        } else if let Some(text) = calculated {
                            match calculator.copy(&text) {
                                Ok(()) => {
                                    view_model.dismiss();
                                    if let Some(session) = command_session {
                                        let _ = render_handle.request_hide_session(session);
                                    }
                                }
                                // The launcher stays open on a failed copy: the
                                // result is still on screen for the user to read,
                                // which is the only thing left that can be done
                                // for them.
                                Err(error) => {
                                    report_status(&mut view_model, format!("Copy failed: {error}"));
                                }
                            }
                        } else {
                            // Everything else — catalog item, plugin item, or a
                            // file the search merged into this generation's answer
                            // — is looked up in that answer. A file item is in
                            // `results` like any other now, so `execute` finds it,
                            // applies the same host-mediated gate, and
                            // `record_selection` below can finally record having
                            // opened it.
                            let learning = search.selection_learning(&owner, &item);
                            let submission = search.execute_owned(&owner, &item, &action).map(|receipt| {
                                if let Some(notice) = command_failure_notice.take() {
                                    view_model.clear_navigation_notice(notice);
                                }
                                if matches!(&receipt.submission, ActionSubmission::Pending(_)) {
                                    previews.retire_for_foreground(&mut view_model, &owner);
                                }
                                if receipt.query_history_allowed {
                                    if let Some(query) = root_submission.as_deref() {
                                        if let Err(error) = query_history.record_submitted(query) {
                                            eprintln!("crikey: query history: {error}");
                                        }
                                    }
                                }
                                receipt.submission
                            });
                            match submission {
                                Ok(ActionSubmission::Completed) => {
                                    if let Some(learning) = learning {
                                        command_projection_dirty = true;
                                        let learning = command_history::Learning::Ordinary(
                                            learning,
                                            history_clock.advance(),
                                        );
                                        if let Err(message) = publish_learning(
                                            learning,
                                            &mut search,
                                            &history_writer,
                                            ranking_reset_pending,
                                            &mut deferred_learning,
                                        ) {
                                            view_model.set_navigation_notice(message);
                                        }
                                    }
                                    view_model.dismiss();
                                    if let Some(session) = command_session {
                                        let _ = render_handle.request_hide_session(session);
                                    }
                                }
                                Ok(ActionSubmission::Pending(request_id)) => {
                                    action_activity.insert(request_id.clone(), hotkey_intent);
                                    if let Some(learning) = learning {
                                        pending_ordinary_learning.insert(request_id.clone(), learning);
                                    }
                                    action_origins.insert(
                                        request_id.clone(),
                                        view_model.view().map(|(view, _)| view).zip(command_session),
                                    );
                                    let message = format!(
                                        "Action pending ({} / request {})",
                                        request_id.plugin.0, request_id.sequence
                                    );
                                    report_status(&mut view_model, message);
                                }
                                Err(error) => {
                                    report_status(&mut view_model, format!("Launch failed: {error}"));
                                }
                            }
                        }
                    }
                    None => {}
                }
                if view_model.standard_surface().is_none() {
                    if let Some(old) = live_standard.take() { search.retire_view(&old.owner, old.context.session); }
                }
                live_standard = view_model.standard_surface().cloned();
                let current_view = view_model.view().map(|(view, _)| view);
                latest_view_refresh = latest_view_refresh.filter(|(view, _)| Some(*view) == current_view);
                for (id, (_, _, view, _)) in &view_requests {
                    if Some(*view) != current_view { search.cancel_action(id); }
                }
                if let Some(route) = view_model.take_page_reopen() {
                    match &route {
                        crikey_ui::NavigationRoute::Standard { owner, producer, route: id, .. } => {
                            if let Some(request) = view_model.open_standard_route(owner.clone(), *producer,
                                crikey_core::structured_view::StructuredRouteOutcome::Replace(id.clone())) {
                                match search.request_view(owner, *producer, request) {
                                    Ok(request) => { view_requests.insert(request, (owner.clone(), *producer, view_model.view().unwrap().0, hotkey_intent)); }
                                    Err(_) => view_model.page_reopen_failed(route, "Owner unavailable".into()),
                                }
                            }
                        }
                        crikey_ui::NavigationRoute::CustomPage { plugin, page_id, .. } => {
                            if let Err(reason) = open_plugin_page(&mut search, &mut view_model, &mut web_page, plugin, page_id, page_window, &applied_appearance) {
                                view_model.page_reopen_failed(route, reason);
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(raw) = take_root_input_refresh(&mut view_model, &mut registry_query_refresh) {
                    effect = Some(UiEffect::Query(raw));
                } else if let Some(command) = input_commands.next() {
                    match &command {
                        crikey_ui::UiCommand::StandardDoubleClick { .. } => standard_activation_session = command_session,
                        crikey_ui::UiCommand::SetLogicalScroll { .. } => {}
                        _ => standard_activation_session = None,
                    }
                    // Capture only this command's actual pre-apply root query,
                    // after all preceding query and route effects have settled.
                    root_submission = if matches!(&command, crikey_ui::UiCommand::ExecuteDefault) {
                        view_model
                            .submitted_root_query()
                            .map(|(query, _, _)| query)
                            .or_else(|| view_model.submitted_command_query())
                            .map(str::to_owned)
                    } else {
                        None
                    };
                    effect =
                        apply_native_command(&mut view_model, &mut retained, &mut hotkey_intent, command);
                } else {
                    if let Some(token) = input_continuation.take() {
                        view_model.finish_input_batch(token);
                    }
                    break;
                }
            }
            if open_shortcut_input
                && retained.explicit_input.is_some()
                && view_model
                    .view()
                    .is_some_and(|(_, kind)| kind == crikey_ui::ViewKind::RootList)
            {
                view_model.apply(crikey_ui::UiCommand::ShowActions);
            }
            // Returning from a failed page republishes root rows synchronously.
            // Attach its diagnostic only afterwards, so that publication cannot
            // erase the message before the next graphical frame.
            if let Some(message) = page_failure_status {
                report_status(&mut view_model, message);
            }

            // The launcher is resident: a dismiss hides the window and the
            // process goes on waiting for its activation hotkey, and only an
            // explicit quit tears it down. Exiting here is what releases the
            // launcher lock and joins every provider supervisor, so quitting
            // through the event loop rather than the process leaves nothing
            // behind for the next launch to trip over.
            match disposition {
                Some(settings::Residency::Hide) => {
                    if let Some(session) = command_session {
                        let _ = render_handle.request_hide_session(session);
                    }
                }
                Some(settings::Residency::Exit) => {
                    quit_after_history_reset = true;
                }
                None => {}
            }
            if quit_after_history_reset && !ranking_reset_pending && shutdown_worker.is_none() {
                if let Ok(epoch) = closed_epoch.map(Ok).unwrap_or_else(|| stop_epochs.advance()) {
                    closed_epoch = Some(epoch);
                    let _ = package_owner.gate.close(epoch);
                    for control in &controls { let _ = control.admission().close(epoch); }
                    action_origins.clear();
                    hotkey_presentations.clear();
                    view_requests.clear();
                    let _ = search.revoke_runtime_owners(&runtime_owners);
                    view_model.close_page();
                    search.close_page();
                    let bundle = package_owner.request_stop(epoch, web_page.request_shutdown(epoch));
                    let jobs = package_jobs.take();
                    let done = shutdown_done.clone();
                    let wake = render_handle.clone();
                    let lock = Arc::clone(&launcher_lock);
                    shutdown_worker = Some(settings::spawn_package_shutdown(jobs, bundle, lock, done, move || {
                        let _ = wake.request_action_completion();
                    }));
                } else {
                    view_model.set_navigation_notice("Shutdown epoch exhausted; plugin mutation unavailable".into());
                }
            }
            if !quit_after_history_reset {
                if let Some(status) = hotkey_recovery {
                    if let Some(diagnostic) = recover_launcher_hotkey(
                        &mut search,
                        &mut view_model,
                        &mut web_page,
                        (&crikey_app::BindingOwner::Launcher, &status),
                        render_handle.is_visible(),
                        &mut prepared_activation,
                        || render_handle.request_activation(),
                    ) {
                        view_model.set_navigation_notice(diagnostic.clone());
                        if let Err(error) = append_startup_log(&diagnostic) {
                            eprintln!("crikey: startup log failed: {error}");
                        }
                    }
                }
            }

            if closed_epoch.is_some() {
                retained.legacy.clear();
                retained.modern.clear();
                retained.native.clear();
                if controls.iter().all(|control| matches!(control.admission().state(), crikey_app::runtime_control::PluginAdmission::Offline { .. })) {
                    retained.legacy_pending = false;
                    retained.modern_pending = false;
                    retained.native_pending = false;
                }
            }
            command_projection_dirty |= command_projection_revision != search.command_snapshot().revision;
            let management_revision = (
                search.command_snapshot().revision,
                search.command_preferences_snapshot().revision,
            );
            if command_management_revision != Some(management_revision) {
                let mut rows = search.command_management_rows();
                for row in &mut rows {
                    if let crikey_ui::ActionTarget::Command(reference) = &row.target {
                        let status = hotkey_report
                            .bindings
                            .get(&crikey_app::BindingOwner::Command(reference.clone()));
                        row.status = Some(format!(
                            "Desired: {} · Active: {} · Source: {}{}",
                            row.command_state
                                .as_ref()
                                .and_then(|state| state.hotkey.as_deref())
                                .unwrap_or("none"),
                            status
                                .and_then(|status| status.active.as_deref())
                                .unwrap_or("none"),
                            preferences.layer.map_or("default", |layer| layer.as_str()),
                            status
                                .and_then(|status| status.problem.as_ref())
                                .map_or(String::new(), |problem| format!(" · {problem:?}"))
                        ));
                    }
                }
                view_model.set_command_management_rows(rows);
                command_management_revision = Some(management_revision);
            }
            if let (Some((view, crikey_ui::ViewKind::RootList)), Some(generation)) =
                (view_model.view(), retained.generation())
            {
                let evidence = vec![
                    Some(query_pipeline.ordinary_search_summary(view.get())),
                    legacy_driver.ordinary_search_summary(view.get()),
                    modern_driver.ordinary_search_summary(view.get()),
                    native_driver.ordinary_search_summary(view.get()),
                    if active_root_query.trim().is_empty() {
                        Some(crikey_app::OrdinarySearchSummary {
                            view: view.get(),
                            generation,
                            providers: Vec::new(),
                        })
                    } else {
                        file_driver.ordinary_search_summary(view.get())
                    },
                    calculator.ordinary_search_summary(view.get()),
                ];
                command_projection_dirty |= evidence != last_ordinary_evidence;
                if command_projection_dirty {
                    let fallback = compose_fallback_search(
                        &active_root_query,
                        view,
                        generation,
                        ordinary_catalog_state,
                        &evidence,
                    );
                    retained.set_builtin(generation, search.result_rows());
                    publish_root_rows(
                        &search,
                        configuration.as_ref().map(|configuration| &configuration.store),
                        &mut retained,
                        &mut view_model,
                        generation,
                        &active_root_query,
                        fallback.as_ref(),
                    );
                    last_ordinary_evidence = evidence;
                    command_projection_revision = search.command_snapshot().revision;
                    command_projection_dirty = false;
                }
            }
            if let Some((view, crikey_ui::ViewKind::Settings)) = view_model.view() {
                let entering = settings_management.panel.view != Some(view);
                let routed = settings_management.route_focus(view, view_model.settings_focus(), &preference_worker);
                if entering {
                    if !routed {
                        settings_management.search(view, command_preferences::SettingsOperation::Search { text: String::new() }, &preference_worker, None);
                    }
                    if let Some(jobs) = package_jobs.as_ref() {
                        settings_management.request(crikey_ui::settings_management::Request::Packages, view, &preference_worker, Some(jobs));
                    }
                }
            }
            settings_management.observe_runtime_state(package_owner.gate.state());
            view_model.set_settings_management(settings_management.panel.clone());
            previews.synchronize(&mut view_model, &search);
            if let Some(frame) = view_model.frame() {
                let _ = render_handle.submit_frame(&frame);
            }
        }))
        .map_err(|error| error.to_string());
    // Only a deliberate exit clears the record; a run that ended in an error
    // leaves its plugin set on disk for the next launch to read.
    if shutdown_failure.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Launcher shutdown could not prove complete service teardown".into());
    }
    if outcome.is_ok() {
        ledger.borrow_mut().mark_clean_shutdown();
    }
    outcome
}
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct ActiveWebSurface {
    surface_id: u64,
    plugin: PluginId,
    storage: WebStorage,
}

struct WebPageRuntime {
    shutdown_epoch: Option<std::num::NonZeroU64>,
    #[cfg(target_os = "linux")]
    supervisor: Option<WebHostSupervisor>,
    #[cfg(target_os = "linux")]
    storage_root: std::path::PathBuf,
    #[cfg(target_os = "linux")]
    wake: WebWake,
    #[cfg(target_os = "linux")]
    active: Option<ActiveWebSurface>,
    #[cfg(target_os = "linux")]
    viewport: (u32, u32),
}

impl WebPageRuntime {
    fn request_shutdown(
        &mut self,
        epoch: std::num::NonZeroU64,
    ) -> Result<settings::WebSettlement, crikey_app::package_jobs::JobError> {
        if self.shutdown_epoch.is_some_and(|previous| previous != epoch) {
            return Err(crikey_app::package_jobs::JobError::new(
                "web-epoch",
                "Web owner shutdown epoch changed",
            ));
        }
        self.shutdown_epoch = Some(epoch);
        self.close("plugin admission permanently closed");
        #[cfg(target_os = "linux")]
        if let Some(supervisor) = &self.supervisor {
            return supervisor
                .request_shutdown(epoch)
                .map(settings::WebSettlement::Owned)
                .map_err(|_| {
                    crikey_app::package_jobs::JobError::new("web-stop", "Web owner teardown request failed")
                });
        }
        Ok(settings::WebSettlement::NoOwner)
    }
    #[cfg(target_os = "linux")]
    fn new(storage_root: std::path::PathBuf, wake: WebWake, viewport: (u32, u32)) -> Self {
        Self {
            shutdown_epoch: None,
            supervisor: None,
            storage_root,
            wake,
            active: None,
            viewport,
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn new() -> Self {
        Self { shutdown_epoch: None }
    }

    #[cfg(target_os = "linux")]
    fn begin_page(&mut self, viewport: (u32, u32)) {
        self.close("page was replaced");
        self.viewport = viewport;
    }

    #[cfg(not(target_os = "linux"))]
    fn begin_page(&mut self, _viewport: (u32, u32)) {}

    #[cfg(target_os = "linux")]
    fn declare(
        &mut self,
        search: &SearchService,
        view_model: &mut LauncherViewModel,
        plugin: &PluginId,
        declaration: &PageWebSurface,
    ) -> Result<(), String> {
        if self.shutdown_epoch.is_some() {
            return Err("Web plugin admission is closed until next launch".into());
        }
        search
            .admit_web_surface(
                plugin,
                !declaration.url.is_empty(),
                declaration.storage == WebStorage::Persistent,
            )
            .map_err(|error| error.to_string())?;

        if let Some(active) = self.active.as_ref() {
            if active.plugin != *plugin {
                return Err(format!(
                    "web surface {} belongs to `{}`, not `{}`",
                    active.surface_id, active.plugin.0, plugin.0
                ));
            }
            if active.storage != declaration.storage {
                return Err("a web surface cannot change its storage mode while it is open".to_owned());
            }
            if declaration.url.is_empty() {
                return Ok(());
            }
            return self
                .supervisor
                .as_ref()
                .ok_or_else(|| "the web-host supervisor is unavailable".to_owned())?
                .navigate(active.surface_id, declaration.url.clone());
        }

        if declaration.url.is_empty() {
            return Err("the first web-surface declaration must name an http or https address".to_owned());
        }
        let supervisor = self
            .supervisor
            .get_or_insert_with(|| WebHostSupervisor::new(self.storage_root.clone(), Arc::clone(&self.wake)));
        let surface_id = supervisor.open(
            plugin.clone(),
            self.viewport.0,
            self.viewport.1,
            declaration.url.clone(),
            declaration.storage,
        )?;
        if !view_model.declare_web_surface(surface_id) {
            supervisor.close("the page no longer accepts the admitted web surface");
            return Err("the page no longer accepts its admitted web surface".to_owned());
        }
        self.active = Some(ActiveWebSurface {
            surface_id,
            plugin: plugin.clone(),
            storage: declaration.storage,
        });
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn declare(
        &mut self,
        _search: &SearchService,
        _view_model: &mut LauncherViewModel,
        _plugin: &PluginId,
        _declaration: &PageWebSurface,
    ) -> Result<(), String> {
        Err(
            "web surfaces require Linux and an installed WPE web host; this launcher remains available without them"
                .to_owned(),
        )
    }

    #[cfg(target_os = "linux")]
    fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.viewport = (width, height);
        let Some(active) = self.active.as_ref() else {
            return Ok(());
        };
        self.supervisor
            .as_ref()
            .ok_or_else(|| "the web-host supervisor is unavailable".to_owned())?
            .resize(active.surface_id, width, height)
    }

    #[cfg(target_os = "linux")]
    fn send_input(&self, input: crikey_ui::WebSurfaceInput) -> Result<(), String> {
        self.supervisor
            .as_ref()
            .ok_or_else(|| "the web-host supervisor is unavailable".to_owned())?
            .send_input(input)
    }

    #[cfg(target_os = "linux")]
    fn send_ime(&self, event: crikey_ui::WebImeEvent) -> Result<(), String> {
        self.supervisor
            .as_ref()
            .ok_or_else(|| "the web-host supervisor is unavailable".to_owned())?
            .send_ime(event)
    }

    #[cfg(target_os = "linux")]
    fn poll(&self) -> Vec<WebHostNotice> {
        self.supervisor
            .as_ref()
            .map_or_else(Vec::new, WebHostSupervisor::poll)
    }

    #[cfg(target_os = "linux")]
    fn close(&mut self, reason: &str) {
        self.active = None;
        if let Some(supervisor) = self.supervisor.as_ref() {
            supervisor.close(reason);
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn close(&mut self, _reason: &str) {}
}

fn open_typed_input(
    model: &mut LauncherViewModel,
    binding: &crikey_app::RootExecutableBinding,
    command: Option<(crikey_core::CommandRef, u64)>,
) -> bool {
    let Some(revision) = crikey_ui::next_inline_input_revision() else {
        model.set_navigation_notice("Command input identity limit reached; restart the launcher.".into());
        return false;
    };
    model.open_inline_arguments(
        revision,
        binding.executable.clone(),
        binding.schema.clone(),
        crikey_app::root_publication_identity(&binding.source),
        command,
    )
}

fn revalidate_root_inline_arguments(search: &SearchService, model: &mut LauncherViewModel) {
    if model.standard_surface().is_none()
        && model
            .inline_arguments()
            .is_some_and(|input| input.view_context.is_none() && search.root_inline_binding(input).is_none())
    {
        model.retire_unavailable_inline_arguments();
    }
}

/// The startup snapshot has no saved command bindings. Retain it solely for
/// launcher-only recovery when the worker cannot establish configuration authority.
struct HotkeyInputs {
    published: Option<(u64, u64, String)>,
    startup_preferences: Arc<crikey_app::CommandPreferencesSnapshot>,
}

impl HotkeyInputs {
    fn new(search: &SearchService) -> Self {
        Self {
            published: None,
            startup_preferences: search.command_preferences_snapshot(),
        }
    }

    fn reconcile(
        &mut self,
        hotkeys: &crikey_app::CommandHotkeys,
        registry: &Arc<crikey_app::CommandRegistrySnapshot>,
        preferences: &Arc<crikey_app::CommandPreferencesSnapshot>,
        activation: String,
        authoritative: Option<bool>,
    ) {
        let preferences = match authoritative {
            None => return,
            Some(true) => preferences,
            Some(false) if self.published.is_none() => &self.startup_preferences,
            Some(false) => return,
        };
        let inputs = (registry.revision, preferences.revision, activation.clone());
        if self.published.as_ref() != Some(&inputs) {
            hotkeys.reconcile(Arc::clone(registry), Arc::clone(preferences), Some(activation));
            self.published = Some(inputs);
        }
    }
}

/// Registration is process-scoped and can finish after the initial window was
/// dismissed. Prepare the recovery session before requesting native activation,
/// so its queued Activated event must not reset the focused Settings route.
fn recover_launcher_hotkey(
    search: &mut SearchService,
    view_model: &mut LauncherViewModel,
    web_page: &mut WebPageRuntime,
    binding: (&crikey_app::BindingOwner, &crikey_app::BindingStatus),
    visible: bool,
    prepared_activation: &mut bool,
    request_activation: impl FnOnce() -> Result<(), crikey_ui::RendererError>,
) -> Option<String> {
    let (owner, status) = binding;
    if *owner != crikey_app::BindingOwner::Launcher || status.active.is_some() {
        return None;
    }
    let problem = status.problem.as_ref()?;
    if !visible {
        activate_launcher_session(search, view_model, web_page);
        match request_activation() {
            Ok(()) => *prepared_activation = true,
            Err(error) => eprintln!("crikey: shortcut recovery activation failed: {error}"),
        }
    }
    let previous = view_model.view();
    let diagnostic = settings::surface_hotkey_failure(
        view_model,
        status.requested.as_deref().unwrap_or("none"),
        &format!("{problem:?}"),
    );
    // A visible custom page may refuse replacement at the navigation bound.
    // Close its real resources only after Settings actually took ownership.
    if view_model.view() != previous
        && view_model
            .view()
            .is_some_and(|(_, kind)| kind == crikey_ui::ViewKind::Settings)
    {
        web_page.close("shortcut recovery opened settings");
        search.close_page();
    }
    Some(diagnostic)
}

fn open_shortcut_settings(
    search: &mut SearchService,
    view_model: &mut LauncherViewModel,
    web_page: &mut WebPageRuntime,
) -> bool {
    // Admission can refuse at the navigation bound. Keep the current page's
    // resources until the model has actually accepted its replacement.
    if view_model.open_settings(None) {
        web_page.close("shortcut opened settings");
        search.close_page();
    }
    view_model
        .view()
        .is_some_and(|(_, kind)| kind == crikey_ui::ViewKind::Settings)
}

/// Admission can pop the logical page on resource refusal. Retire its physical
/// owners synchronously before the host starts reopening the previous entry.
fn admit_page_frame(
    search: &mut SearchService,
    model: &mut LauncherViewModel,
    web: &mut WebPageRuntime,
    frame: Arc<crikey_core::PageFrame>,
) -> crikey_ui::PageUpdate {
    let publication = model.update_page(frame, false);
    if publication == crikey_ui::PageUpdate::ResourceRefused {
        web.close("page exceeded navigation resource limit");
        search.close_page();
    }
    publication
}

/// Toggle hides the native session before its queued Dismiss reaches the model.
/// A later input receipt in that drain must honor that boundary, without
/// resetting a genuinely visible root and its deliberately retained scope.
fn reconcile_shortcut_input_visibility(
    search: &mut SearchService,
    model: &mut LauncherViewModel,
    web: &mut WebPageRuntime,
    native_visible: bool,
) {
    if !native_visible && model.is_visible() {
        activate_launcher_session(search, model, web);
    }
}

fn open_typed_shortcut_input(
    search: &mut SearchService,
    model: &mut LauncherViewModel,
    web: &mut WebPageRuntime,
    retained: &mut RetainedRows,
    (reference, registry_revision): (&crikey_core::CommandRef, u64),
    binding: &crikey_app::RootExecutableBinding,
    native_visible: bool,
) -> Option<String> {
    let row = search
        .command_management_rows()
        .into_iter()
        .find(|row| row.target == crikey_ui::ActionTarget::Command(reference.clone()))?;
    reconcile_shortcut_input_visibility(search, model, web, native_visible);
    if !model.open_root_input(crikey_ui::RootInputScope::Clear) {
        return None;
    }
    web.close("shortcut opened typed input");
    search.close_page();
    let query = row.label.clone();
    model.apply(crikey_ui::UiCommand::SetQuery(query.clone()));
    if !open_typed_input(model, binding, Some((reference.clone(), registry_revision))) {
        return None;
    }
    retained.explicit_input = Some(row);
    Some(query)
}

fn open_shortcut_input(
    search: &mut SearchService,
    view_model: &mut LauncherViewModel,
    web_page: &mut WebPageRuntime,
    retained: &mut RetainedRows,
    reference: &crikey_core::CommandRef,
    native_visible: bool,
) -> Option<String> {
    let row = search
        .command_management_rows()
        .into_iter()
        .find(|row| row.target == crikey_ui::ActionTarget::Command(reference.clone()))?;
    reconcile_shortcut_input_visibility(search, view_model, web_page, native_visible);
    // The model preserves logical root scope before covering the entry, without
    // selecting a new scope or carrying a page/standard surface's scope.
    if !view_model.open_root_input(crikey_ui::RootInputScope::PreserveIfRoot) {
        return None;
    }
    web_page.close("shortcut opened required input");
    search.close_page();
    let query = row.label.clone();
    view_model.apply(crikey_ui::UiCommand::SetQuery(query.clone()));
    retained.explicit_input = Some(row);
    // The ordinary query effect keeps every search and catalog generation aligned.
    Some(query)
}

fn finish_launcher_activation(
    search: &mut SearchService,
    view_model: &mut LauncherViewModel,
    web_page: &mut WebPageRuntime,
    prepared_activation: &mut bool,
) {
    if *prepared_activation {
        *prepared_activation = false;
    } else {
        activate_launcher_session(search, view_model, web_page);
    }
}

fn activate_launcher_session(
    search: &mut SearchService,
    view_model: &mut LauncherViewModel,
    web_page: &mut WebPageRuntime,
) {
    // Native activation can supersede a queued dismissal before the event
    // loop receives it. Retire every old page owner, not just its model.
    web_page.close("launcher session was replaced");
    search.close_page();
    view_model.dismiss();
    view_model.activate();
}

/// Retires the failed page and returns the diagnostic to report after the
/// caller drains the root query refresh, before presenting its next frame.
fn close_failed_web_page(
    runtime: &mut WebPageRuntime,
    search: &mut SearchService,
    view_model: &mut LauncherViewModel,
    message: String,
) -> String {
    runtime.close("web surface failed");
    search.close_page();
    view_model.close_page();
    format!("Page closed: {message}")
}

fn project_applied_navigation(
    hotkey_report: &crikey_app::ReconcileReport,
    applied_navigation: &crikey_ui::navigation::CompiledNavigation,
) -> (Arc<crikey_ui::navigation::CompiledNavigation>, Vec<String>) {
    let mut unavailable = Vec::new();
    let mut diagnostics = hotkey_report
        .bindings
        .iter()
        .filter_map(|(owner, status)| {
            status.problem.as_ref().map(|problem| {
                format!(
                    "Shortcut {owner:?}: desired {:?}, active {:?}: {problem:?}",
                    status.requested, status.active
                )
            })
        })
        .collect::<Vec<_>>();
    diagnostics.extend(
        hotkey_report
            .cleanup_failures
            .iter()
            .map(|failure| format!("Shortcut cleanup {}: {}", failure.accelerator, failure.error)),
    );
    for (owner, status) in &hotkey_report.bindings {
        if let Some(chord) = status
            .active
            .as_deref()
            .and_then(|text| crikey_platform::Accelerator::parse(text).ok())
        {
            unavailable.push(chord);
            let source = if *owner == crikey_app::BindingOwner::Launcher {
                crikey_ui::navigation::ShortcutSource::AppliedActivation
            } else {
                crikey_ui::navigation::ShortcutSource::AppliedCommand
            };
            if let Some(conflict) = applied_navigation.conflict(chord, source) {
                diagnostics.push(format!("Navigation shortcut {} unavailable: actually-held OS shortcut ({:?}); desired configuration is separate", chord.canonical(), conflict.source));
            }
        }
    }
    for failure in &hotkey_report.cleanup_failures {
        if let Ok(chord) = crikey_platform::Accelerator::parse(&failure.accelerator) {
            unavailable.push(chord);
            if applied_navigation
                .conflict(chord, crikey_ui::navigation::ShortcutSource::AppliedCommand)
                .is_some()
            {
                diagnostics.push(format!("Navigation shortcut {} unavailable: OS grab cleanup failed; the previous grab may still be held", failure.accelerator));
            }
        }
    }
    (
        Arc::new(applied_navigation.without_chords(&unavailable)),
        diagnostics,
    )
}

fn apply_interface_preferences(
    store: Option<&ConfigStore>,
    handle: &crikey_ui::NativeLauncherHandle,
    model: &mut LauncherViewModel,
    navigation: &mut Arc<crikey_ui::navigation::CompiledNavigation>,
) -> bool {
    let mut errors = Vec::new();
    match crikey_app::launcher_settings::configured_appearance(store) {
        Ok(preferences) => {
            if let Err(error) = handle.set_appearance(preferences) {
                errors.push(format!("Appearance retained: {error}"));
            }
        }
        Err(error) => errors.push(format!(
            "Appearance not applied; retaining last-good/default appearance: {error}"
        )),
    }
    let changed = match crikey_app::launcher_settings::configured_navigation(store) {
        Ok(compiled) if compiled != **navigation => {
            *navigation = Arc::new(compiled);
            true
        }
        Ok(_) => false,
        Err(error) => {
            errors.push(format!(
                "Navigation not applied; retaining last-good/default bindings: {error}"
            ));
            false
        }
    };
    let diagnostic = (!errors.is_empty()).then(|| errors.join("; "));
    if let Some(diagnostic) = &diagnostic {
        eprintln!("crikey: {diagnostic}");
    }
    model.set_interface_diagnostic(crikey_ui::InterfaceDiagnosticSource::Preferences, diagnostic);
    changed
}

/// Opens a plugin-drawn page and puts it on screen.
///
/// First admit the bounded logical route, then close old resources and open
/// a fresh page session. Failure leaves a host-owned unavailable route with Back,
/// never an orphaned session or an action replay.
fn open_plugin_page(
    search: &mut SearchService,
    view_model: &mut LauncherViewModel,
    web_page: &mut WebPageRuntime,
    plugin: &PluginId,
    page_id: &str,
    window: (u32, u32),
    appearance: &crikey_ui::appearance::ResolvedAppearance,
) -> Result<(), String> {
    let (width, height) = initial_page_viewport(window.0, window.1, appearance);
    // The submission left "Action pending" on the row. The action did not stay
    // pending, it became a page; leaving the message there would go on telling
    // the user to wait after the page has opened and closed again.
    let _ = view_model.set_selected_status(String::new());
    // Empty until the plugin answers: the host draws the sheet, so an unfilled
    // page is a blank panel rather than a hole. `stale` says the host is
    // waiting, and `answered` says nothing has ever been drawn here, which is
    // what earns the loading state on the sheet rather than only in the
    // footer.
    let shown = view_model.open_page(PageSurface {
        plugin: plugin.clone(),
        page_id: page_id.to_owned(),
        plugin_name: plugin.0.clone(),
        frame: Arc::new(crikey_core::PageFrame::default()),
        stale: true,
        answered: false,
        web_surface_id: None,
        web_frame: None,
        web_generation: 0,
        web_caret_area: None,
    });
    if !shown {
        return Ok(());
    }
    // Admit the logical entry before retiring any live resource. Refusal at the
    // navigation bound must leave the existing page usable.
    web_page.begin_page((width, height));
    if let Err(error) = search.open_page(plugin, page_id, width, height, appearance.page_palette()) {
        let reason = error.to_string();
        view_model.page_reopen_failed(
            crikey_ui::NavigationRoute::CustomPage {
                plugin: plugin.clone(),
                page_id: page_id.into(),
                title: plugin.0.clone(),
            },
            reason.clone(),
        );
        return Err(reason);
    }
    Ok(())
}

/// Tells the operator about an action's outcome and puts it on the selected
/// result.
///
/// The launcher can only show the message when a result is selected, and the
/// list may have emptied while the action was running. In that case the
/// message would otherwise vanish, so say plainly that it is not on screen
/// rather than leaving the operator to wonder why nothing appeared.
fn report_status(view_model: &mut LauncherViewModel, message: String) {
    eprintln!("crikey: {message}");
    if !view_model.set_selected_status(message) {
        eprintln!("crikey: no result is selected, so the message above is not shown in the launcher");
    }
}

/// Announces every §13.5 concurrency refusal that has appeared since the last
/// turn, naming the kind of work that was turned away.
///
/// The per-kind breakdown is the point: refused catalog builds mean the plugin
/// declared too small a `max-catalog-tasks` for the rebuild the launcher asks
/// for at startup, while refused suggestions mean the user is typing faster
/// than the plugin can answer. Reporting only a total would tell an operator
/// that something is throttled without telling them what to change.
fn report_concurrency_refusals(
    reported: &mut std::collections::BTreeMap<PluginId, crikey_app::ConcurrencyRefusals>,
    health: Vec<(PluginId, crikey_app::PluginHealth)>,
) {
    for (plugin, health) in health {
        let observed = health.concurrency_refusals;
        let previous = reported.get(&plugin).copied().unwrap_or_default();
        if observed == previous {
            continue;
        }
        for kind in crikey_app::BudgetKind::ALL {
            let delta = observed.of(kind).saturating_sub(previous.of(kind));
            if delta != 0 {
                eprintln!(
                    "crikey: plugin `{}` refused {delta} {} unit(s) at its declared concurrency limit",
                    plugin.0,
                    refusal_kind_name(kind)
                );
            }
        }
        reported.insert(plugin, observed);
    }
}

/// The manifest spelling of a budget kind, so the diagnostic names the key the
/// operator would edit.
fn refusal_kind_name(kind: crikey_app::BudgetKind) -> &'static str {
    match kind {
        crikey_app::BudgetKind::Suggestion => "suggestion",
        crikey_app::BudgetKind::Action => "action",
        crikey_app::BudgetKind::Background => "background",
        crikey_app::BudgetKind::Catalog => "catalog",
    }
}

/// Reads a platform path-list environment variable as plugin roots.
///
/// Empty components are ignored instead of becoming the current directory,
/// and duplicate roots are removed while preserving the operator's order.
/// Scanning one root twice would try to register every plugin twice and turn a
/// harmless repeated path into a spurious duplicate-plugin diagnostic.
fn configured_plugin_roots(variable: &str) -> Vec<std::path::PathBuf> {
    let Some(value) = std::env::var_os(variable) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for root in std::env::split_paths(&value) {
        if root.as_os_str().is_empty() || roots.contains(&root) {
            continue;
        }
        roots.push(root);
    }
    roots
}

/// Builds the remote catalog service from configuration (spec 2.2, ADR-0016).
///
/// Every failure below degrades to "no remote source" or "no trusted key" and
/// is reported, never fatal: a launcher that refused to start because a shared
/// index was misdeclared would be a worse launcher than one that starts without
/// it. An empty declaration is the default and produces a service that does
/// nothing at all.
fn remote_catalog_service(
    directories: &StandardDirectories,
    configuration: Option<&LauncherConfiguration>,
) -> RemoteCatalogService {
    let idle = |sources| {
        RemoteCatalogService::new(
            sources,
            Arc::new(DefaultCatalogFetcher),
            Arc::new(crikey_package_manager::TrustStore::empty()),
        )
    };
    let Some(configuration) = configuration else {
        return idle(Vec::new());
    };
    let declared = match crikey_config::remote_catalog_sources(&configuration.store) {
        Ok(declared) => declared,
        Err(error) => {
            eprintln!("crikey: remote catalog sources unavailable: {error}");
            return idle(Vec::new());
        }
    };
    if declared.is_empty() {
        return idle(Vec::new());
    }
    let sources: Vec<RemoteSource> = declared
        .iter()
        .map(|declared| {
            let mut source = RemoteSource::new(&declared.name, &declared.url);
            source.interval_ms = declared.interval_ms;
            source.max_bytes = declared.max_bytes;
            source.require_signature = declared.require_signature;
            source.signing_key = declared.signing_key.clone();
            source
        })
        .collect();
    // An unreadable trust store leaves an empty one, which refuses every source
    // that requires a signature by name rather than admitting it unchecked.
    let trust = match crikey_package_manager::TrustStore::load(directories) {
        Ok(trust) => trust,
        Err(error) => {
            eprintln!(
                "crikey: trusted key store unavailable: {error}; \
                 remote catalog sources requiring a signature will be refused"
            );
            crikey_package_manager::TrustStore::empty()
        }
    };
    RemoteCatalogService::new(sources, Arc::new(DefaultCatalogFetcher), Arc::new(trust))
}

/// The launcher's live view of the layered configuration (spec 21).
struct LauncherConfiguration {
    store: ConfigStore,
    publisher: ConfigurationPublisher,
    reload_interval: Duration,
    checked: Instant,
    /// Set when a reload replaced [`Self::store`], and cleared by
    /// [`Self::take_reloaded`].
    ///
    /// The launcher's own settings — the activation hotkey among them — are not
    /// published to plugins, so they are invisible to the publisher's coalesced
    /// state and need their own edge. One flag rather than a comparison of the
    /// two stores: the question is "did the file change", and the file changing
    /// is exactly what this records.
    reloaded: bool,
}

impl LauncherConfiguration {
    fn load(
        directories: &StandardDirectories,
        session_overrides: &[(String, String)],
    ) -> Result<Self, String> {
        Self::load_store(directories, session_overrides).map(Self::from_store)
    }

    fn load_store(
        directories: &StandardDirectories,
        session_overrides: &[(String, String)],
    ) -> Result<ConfigStore, String> {
        let policy = administrator_policy_path(DirectoryConvention::current());
        let mut store =
            ConfigStore::load_with_overrides(directories, Some(policy.as_path()), session_overrides)
                .map_err(|_| "cannot load the configuration".to_owned())?;
        let problems = config_commands::register_schemas(&mut store, directories)?;
        if !problems.is_empty() {
            eprintln!(
                "crikey: {} plugin configuration schema declaration(s) unavailable",
                problems.len()
            );
        }
        Ok(store)
    }

    fn from_store(store: ConfigStore) -> Self {
        let publisher = ConfigurationPublisher::new(
            millis(&store, KEY_COALESCE_MS),
            millis(&store, KEY_MAXIMUM_WAIT_MS),
        );
        Self {
            reload_interval: millis(&store, KEY_RELOAD_INTERVAL_MS),
            store,
            publisher,
            checked: Instant::now(),
            reloaded: false,
        }
    }

    fn seed(&mut self, now: Instant) {
        self.publisher.observe(self.store.configuration_snapshot(), now);
    }

    /// Whether the store has been replaced since this was last asked.
    fn take_reloaded(&mut self) -> bool {
        std::mem::take(&mut self.reloaded)
    }

    fn poll(
        &mut self,
        now: Instant,
        worker: &command_preferences::PreferenceWorker,
    ) -> Option<crikey_app::PluginConfiguration> {
        if now.duration_since(self.checked) >= self.reload_interval
            && worker.submit(command_preferences::Request::Poll).is_ok()
        {
            self.checked = now;
        }
        let coalesced = self.publisher.coalesced();
        let state = self.publisher.poll(now)?;
        if coalesced > 0 {
            eprintln!("crikey: configuration reloaded; {coalesced} intermediate edit(s) coalesced");
        }
        Some(state.plugins().clone())
    }
}

/// A duration from a millisecond-valued configuration key.
///
/// An unparseable value falls back to the built-in default rather than failing the
/// launch, and says so: a timing hint is not worth refusing to start over.
fn millis(store: &ConfigStore, key: &str) -> Duration {
    let built_in = crikey_config::BUILT_IN_DEFAULTS
        .iter()
        .find(|(name, _)| *name == key)
        .and_then(|(_, value)| value.parse::<u64>().ok())
        .unwrap_or(0);
    match store.get(key) {
        None => Duration::from_millis(built_in),
        Some(text) => match text.parse::<u64>() {
            Ok(value) => Duration::from_millis(value),
            Err(_) => {
                eprintln!("crikey: `{key}` is not a whole number of milliseconds; using {built_in}");
                Duration::from_millis(built_in)
            }
        },
    }
}

/// The user's query aliases, as configured (spec 21.2).
///
/// Written as an `[aliases]` table, one entry per abbreviation:
///
/// ```toml
/// [aliases]
/// ss = "Settings"
/// vsc = "Visual Studio Code"
/// ```
fn configured_aliases(store: &ConfigStore) -> AliasTable {
    AliasTable::new(store.aliases())
}

/// The pipeline bounds this launch runs under, with `launcher.max-results`
/// applied (spec 21.2).
///
/// The one launcher-wide setting that observably changes a running launcher:
/// it caps the results one query may produce across all plugins, so lowering it
/// in `config.toml` is visible in the next query's row count. The aggregator's
/// own default stands when the key is absent, which is why this crate does not
/// carry a second copy of that number.
fn pipeline_config(configuration: Option<&LauncherConfiguration>) -> PipelineConfig {
    pipeline_config_store(configuration.map(|configuration| &configuration.store))
}

fn pipeline_config_store(store: Option<&ConfigStore>) -> PipelineConfig {
    let mut config = PipelineConfig::default();
    let Some(text) = store.and_then(|store| store.get(KEY_MAX_RESULTS)) else {
        return config;
    };
    match text.parse::<usize>() {
        Ok(0) | Err(_) => {
            eprintln!(
                "crikey: `{KEY_MAX_RESULTS}` must be a positive whole number; \
                 using the built-in ceiling of {}",
                config.limits.max_items_per_query
            );
        }
        Ok(limit) => {
            config.limits.max_items_per_query = limit;
            // The intake queue's item capacity is derived from the same ceiling in
            // `PipelineConfig::default`; leaving it behind would let the queue
            // accept more than the aggregator will ever merge.
            config.intake_limits.capacity_items = limit;
        }
    }
    config
}

/// Hands one complete configuration state to every provider that can carry it.
///
/// Modern and native only. The Legacy Compatibility Layer keeps Keypirinha
/// configuration syntax and its own notification contract (spec 21.1 last line,
/// spec 14); routing a legacy plugin's settings through this store would change
/// the format its own configuration path already reads.
fn publish_configuration(
    modern: &ModernDriver,
    native: &NativeDriver,
    state: crikey_app::PluginConfiguration,
) {
    modern.publish_configuration(state.clone());
    native.publish_configuration(state);
}

/// Resident rescans retain absent managed roots: installing later creates them.
fn resident_schema_roots(
    directories: &StandardDirectories,
    modern: &[std::path::PathBuf],
    native: &[std::path::PathBuf],
) -> Vec<(PluginKind, std::path::PathBuf)> {
    let mut roots = Vec::new();
    for (kind, configured) in [(PluginKind::Modern, modern), (PluginKind::Native, native)] {
        roots.extend(configured.iter().cloned().map(|root| (kind, root)));
        let managed = directories.plugin_dir(kind);
        if !configured.contains(&managed) {
            roots.push((kind, managed));
        }
    }
    roots
}

/// Every root a provider scans for `kind`: the operator's `CRIKEY_*_ROOTS`
/// first, then the standard directory `crikey plugin install` writes to.
///
/// Both, in that order, and this is the seam that makes `crikey plugin install`
/// mean anything: an installed plugin lives under
/// [`StandardDirectories::plugin_dir`] and would never be discovered if the
/// launcher only scanned the environment variables. The environment keeps
/// precedence so a developer pointing the launcher at a working tree still
/// shadows their installed copy, and duplicates are removed so one path named
/// twice is not a spurious duplicate-plugin diagnostic.
pub(crate) fn discovery_roots(
    kind: PluginKind,
    configured: Vec<std::path::PathBuf>,
    directories: &StandardDirectories,
) -> Vec<std::path::PathBuf> {
    let mut roots = configured;
    let installed = directories.plugin_dir(kind);
    // A standard install directory that does not exist is a fresh profile with
    // nothing installed yet — the ordinary first-run state, not a failure.
    // Handing it to a provider anyway opened `crikey run` with `cannot scan
    // modern plugin root: No such file or directory` on a correct install,
    // which reads as a broken download, contradicts `crikey plugin doctor`
    // calling the same profile healthy, and drowns the scan failures that do
    // mean something. `crikey_config::discover_plugin_schemas` already takes
    // this view of a missing root, so this makes the runtimes agree.
    //
    // Only a definite absence is dropped. `try_exists` reports an error when
    // the answer is unknown — a parent that cannot be traversed, say — and that
    // root is still handed over, so a permission problem or a file where the
    // directory should be is reported exactly as loudly as before. A root the
    // operator named themselves is never dropped either: a directory they named
    // and does not exist is their mistake to hear about. Nothing is created
    // here; scanning must not have the side effect of installing.
    if !roots.iter().any(|root| root == &installed) && installed.try_exists().unwrap_or(true) {
        roots.push(installed);
    }
    roots
}

/// Directories scanned for legacy packages on the live path (spec 14.3).
///
/// Read from `CRIKEY_LEGACY_PACKAGE_ROOTS` using the platform path-list syntax,
/// so an operator can point `crikey run` at their installed packages today.
/// Resolving roots from the settings file (spec 14.7) is left to a later
/// milestone; an unset variable means no legacy roots, which loads nothing
/// rather than failing.
pub(crate) fn legacy_package_roots() -> Vec<std::path::PathBuf> {
    configured_plugin_roots("CRIKEY_LEGACY_PACKAGE_ROOTS")
}

/// Directories scanned for modern python plugins on the live path (spec 15.1).
///
/// Read from `CRIKEY_MODERN_PLUGIN_ROOTS` using the platform path-list syntax,
/// mirroring [`legacy_package_roots`]. Each root holds `<id>/crikey.toml`
/// plugin subdirectories (contract §11). An unset variable means no modern
/// roots, which loads nothing rather than failing — `crikey run` is unchanged
/// on a host with none.
pub(crate) fn modern_plugin_roots() -> Vec<std::path::PathBuf> {
    configured_plugin_roots("CRIKEY_MODERN_PLUGIN_ROOTS")
}

/// Directories scanned for native packages on the live path (spec 16.1).
///
/// The native provider performs manifest and platform/architecture filtering;
/// this helper only applies the platform path-list syntax and keeps an unset
/// variable equivalent to an empty discovery set.
pub(crate) fn native_plugin_roots() -> Vec<std::path::PathBuf> {
    configured_plugin_roots("CRIKEY_NATIVE_PLUGIN_ROOTS")
}

/// The offline modern package index root, read from `CRIKEY_MODERN_INDEX_ROOT`
/// (the same path-var discipline as [`modern_plugin_roots`]).
///
/// Unset means NO index: declared dependencies do not resolve, and such plugins
/// are recorded unavailable with a clear reason, rather than the launcher
/// trusting a shared, world-writable directory as the hash-verification trust
/// root (spec 15.4). It never defaults to a temporary directory.
fn modern_index_root() -> Option<std::path::PathBuf> {
    std::env::var_os("CRIKEY_MODERN_INDEX_ROOT")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}

/// Where the startup-recovery journal lives, read from
/// `CRIKEY_STARTUP_JOURNAL`, else a per-user state directory
/// (`$XDG_STATE_HOME/crikey`, else `$HOME/.local/state/crikey`).
///
/// `None` when no per-user location can be determined. The journal decides
/// whether third-party plugins load at all, so a shared temporary directory is
/// not an acceptable fallback: any local user could plant a record there and
/// either force this account into safe mode or hide a real crash loop from it.
/// Losing recovery for the launch is the smaller failure, and it is announced.
fn startup_journal_path() -> Option<std::path::PathBuf> {
    if let Some(value) = std::env::var_os("CRIKEY_STARTUP_JOURNAL").filter(|value| !value.is_empty()) {
        return Some(std::path::PathBuf::from(value));
    }
    per_user_state_dir().map(|base| base.join("startup.json"))
}

/// Persists the journal, degrading to a diagnostic.
///
/// An unwritable journal costs the next launch its recovery evidence; it must
/// never cost this one its startup.
fn commit_startup_journal(journal: &StartupJournal) {
    if let Err(error) = journal.save() {
        eprintln!("crikey: cannot write the startup-recovery journal: {error}");
    }
}

/// Where the persistent ranking history lives, read from
/// `CRIKEY_SELECTION_HISTORY`, else the same per-user state directory the
/// startup journal uses.
///
/// `None` when no per-user location can be determined, for the same reason the
/// journal refuses one: a shared temporary directory would let any local user
/// plant a record, and this one steers which results the account is shown.
/// Losing history for the launch is the smaller failure, and it is announced.
fn selection_history_path() -> Option<std::path::PathBuf> {
    if let Some(value) = std::env::var_os("CRIKEY_SELECTION_HISTORY").filter(|value| !value.is_empty()) {
        return Some(std::path::PathBuf::from(value));
    }
    per_user_state_dir().map(|base| base.join("selection-history.json"))
}

/// Wall-clock seconds since the Unix epoch, forbidden from going backwards.
///
/// Recency is scored as `now - last_selected`, saturating at zero, so a clock
/// that steps backwards — an NTP correction, a daylight-saving misconfiguration
/// repaired mid-session — would make every recent selection look like it
/// happened in the future and collapse the whole recency term to a flat
/// maximum. Worse, a selection *recorded* under a rewound clock stays wrong on
/// disk for as long as the entry lives. Clamping to the highest value already
/// observed costs a few seconds of frozen recency after a backwards step and
/// keeps the ordering monotone, which is the property the ranker documents.
///
/// A clock the system cannot read at all reads as the epoch, which is the same
/// answer a fresh history already assumes.
#[derive(Debug, Default)]
struct HistoryClock {
    highest: u64,
}

impl HistoryClock {
    /// Samples the system clock and returns the value ranking should use.
    fn advance(&mut self) -> u64 {
        let sampled = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since_epoch| since_epoch.as_secs());
        self.observe(sampled)
    }

    /// The clamp itself, separated from the sample because a test cannot make
    /// the host's clock step backwards and the clamp is the part that has to
    /// be right when it does.
    fn observe(&mut self, sampled: u64) -> u64 {
        self.highest = self.highest.max(sampled);
        self.highest
    }
}

/// The startup-recovery record of the launch in progress (spec 24.2).
///
/// Two parties write it and neither can own it alone: the composition root
/// refreshes the active plugin set as each provider finishes loading, and the
/// renderer callback — which `NativeLauncher::run` takes by value for the rest
/// of the process — records that the launch became usable. Hence one cell both
/// hold, rather than a journal moved into the callback and unreachable
/// afterwards.
///
/// A launcher with no per-user state directory carries no journal; every method
/// here is then a no-op, so the absence is handled once at construction instead
/// of at every call site.
#[derive(Debug)]
struct StartupLedger {
    journal: Option<StartupJournal>,
    ready: bool,
}

impl StartupLedger {
    fn new(journal: Option<StartupJournal>) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            journal,
            ready: false,
        }))
    }

    /// Persists the plugins this launch would blame if it died right now.
    ///
    /// Repeats the verdict `begin_startup` already reached; it never charges a
    /// second attempt.
    fn record_active(&mut self, plugins: &[PluginId]) {
        if let Some(journal) = self.journal.as_mut() {
            journal.record_active_plugins(plugins);
            commit_startup_journal(journal);
        }
    }

    /// Clears the failure run, once, on proof that the renderer came up.
    fn mark_renderer_running(&mut self) {
        if self.ready {
            return;
        }
        self.ready = true;
        if let Some(journal) = self.journal.as_mut() {
            journal.mark_ready();
            commit_startup_journal(journal);
        }
    }

    /// Clears the abnormal-shutdown record after a deliberate exit.
    fn mark_clean_shutdown(&mut self) {
        if let Some(journal) = self.journal.as_mut() {
            journal.mark_clean_shutdown();
            commit_startup_journal(journal);
        }
    }
}

/// Wraps the launcher callback so the first event the event loop delivers is
/// what marks this launch ready (spec 24.2).
///
/// `NativeLauncherHandle::request_activation` only QUEUES an event. The window
/// and GPU are created afterwards, from the event loop's `resumed`, and a
/// failure there is terminal: the renderer clears its visible bit and exits,
///
/// which drops the queued activation before any `NativeLauncherEvent` is
/// dispatched. So no event reaching this callback is the observable signature
/// of a renderer that never started, and the first event that does reach it is
/// the earliest proof available to a host that one did.
///
/// Marking ready next to `request_activation` instead would persist zero
/// failures for every launch that dies in renderer startup, and a repeated
/// renderer crash could never reach safe mode — the loop 24.2 exists for.
fn ready_on_first_event<F>(
    ledger: Rc<RefCell<StartupLedger>>,
    mut deliver: F,
) -> impl FnMut(NativeLauncherEvent)
where
    F: FnMut(NativeLauncherEvent) + 'static,
{
    move |event| {
        ledger.borrow_mut().mark_renderer_running();
        deliver(event);
    }
}
/// The persistent search-catalog cache root, read from
/// `CRIKEY_CATALOG_CACHE_ROOT`.
///
/// Unset defaults to a private per-user cache directory, never a shared
/// temporary directory. The cache contains plugin-supplied catalog data and
/// is therefore treated as a trust boundary just like the managed environment
/// and Legacy Compatibility Layer caches.
pub(crate) fn catalog_cache_root() -> Result<std::path::PathBuf, String> {
    if let Some(value) = std::env::var_os("CRIKEY_CATALOG_CACHE_ROOT").filter(|value| !value.is_empty()) {
        let path = std::path::PathBuf::from(value);
        create_private_dir(&path)?;
        return Ok(path);
    }
    let base = per_user_cache_base("the search catalog", "CRIKEY_CATALOG_CACHE_ROOT")?;
    let path = base.join("catalog");
    create_private_dir(&path)?;
    Ok(path)
}

/// The managed-environment cache root, read from `CRIKEY_MODERN_CACHE_ROOT`.
///
/// Unset defaults to a NON-world-writable per-user directory
/// (`$XDG_CACHE_HOME/crikey/modern`, else `$HOME/.cache/crikey/modern`), created
/// `0700` on unix. This is security-critical: [`EnvironmentStore`] reuses a
/// committed env at `cache_root/<env_id>` by PATH with no re-verification of the
/// on-disk bytes, and `<env_id>` is a predictable SHA-256, so a world-writable
/// cache (such as `env::temp_dir()`) would let a local attacker pre-plant
/// `cache_root/<env_id>/site/<evil>.py` that the victim then imports under `-S`.
/// The default is therefore per-user and is NEVER a shared temporary directory;
/// when no per-user location can be determined the launcher refuses rather than
/// fall back to one.
fn modern_cache_root() -> Result<std::path::PathBuf, String> {
    if let Some(value) = std::env::var_os("CRIKEY_MODERN_CACHE_ROOT").filter(|value| !value.is_empty()) {
        let path = std::path::PathBuf::from(value);
        create_private_dir(&path)?;
        return Ok(path);
    }
    let base = per_user_cache_base("modern plugins", "CRIKEY_MODERN_CACHE_ROOT")?;
    let dir = base.join("modern");
    create_private_dir(&dir)?;
    Ok(dir)
}
/// The legacy archive extraction root, read from `CRIKEY_LEGACY_CACHE_ROOT`.
///
/// The loader trusts an existing content-addressed extraction directory, so a
/// shared temporary directory would let another local process plant plugin
/// files before the child interpreter imports them. The default is per-user
/// and restricted to this account, just like the modern environment cache.
pub(crate) fn legacy_cache_root() -> Result<std::path::PathBuf, String> {
    if let Some(value) = std::env::var_os("CRIKEY_LEGACY_CACHE_ROOT").filter(|value| !value.is_empty()) {
        let path = std::path::PathBuf::from(value);
        create_private_dir(&path)?;
        return Ok(path);
    }
    let base = per_user_cache_base("legacy packages", "CRIKEY_LEGACY_CACHE_ROOT")?;
    let path = base.join("legacy");
    create_private_dir(&path)?;
    Ok(path)
}
/// The per-user cache directory CriKey owns, or a message naming what to set.
///
/// [`StandardDirectories`] is the one place that knows a platform's layout:
/// `$XDG_CACHE_HOME/crikey` here, `%LOCALAPPDATA%\CriKey\Cache` on Windows,
/// `~/Library/Caches/CriKey` on macOS. The XDG walk this replaced resolved
/// through `HOME`, which a Windows session started from Explorer does not set,
/// so every cache root below refused and the launcher exited before it could
/// show a window.
fn per_user_cache_base(purpose: &str, override_name: &str) -> Result<std::path::PathBuf, String> {
    StandardDirectories::for_process()
        .map(|directories| directories.cache_dir().to_path_buf())
        .map_err(|error| {
            format!(
                "cannot determine a per-user cache directory for {purpose}: {error} (set \
                 {override_name} or CRIKEY_CACHE_DIR; refusing to use a world-writable shared \
                 temporary directory as a trust root)"
            )
        })
}

/// The per-user state directory CriKey owns, or `None` with the reason left to
/// the caller to announce.
///
/// State is not disposable — it carries the startup-recovery journal and the
/// ranking history — so it has its own platform-resolved location rather than
/// living in the cache.
fn per_user_state_dir() -> Option<std::path::PathBuf> {
    StandardDirectories::for_process()
        .ok()
        .map(|directories| directories.state_dir().to_path_buf())
}

/// Records a fatal startup failure where a desktop launch can be seen to have
/// failed: the per-user `startup.log`, and on Windows a dialog naming it.
///
/// `crikey-launcher` is GUI-subsystem on Windows, so the stderr line the caller
/// has already written is discarded by the operating system. Without this the
/// owner double-clicks a shortcut, nothing appears, and no evidence of why
/// exists anywhere on the machine — indistinguishable from a corrupt download.
/// The dialog names the log because a second failure is diagnosed from the
/// file, not from a box that has already been dismissed.
fn report_desktop_startup_failure(diagnostic: &str) {
    let shown = match append_startup_log(diagnostic) {
        Ok(path) => format!("{diagnostic}\n\nThis was appended to {}.", path.display()),
        // The log is the durable half and the dialog is the visible half.
        // Losing the first must not cost the second, so the dialog carries the
        // reason the log is missing rather than the launch losing both.
        Err(reason) => format!("{diagnostic}\n\nThe startup log could not be written: {reason}"),
    };
    show_startup_failure_dialog(&shown);
}

/// Appends one timestamped line to `startup.log` in the per-user state
/// directory and returns the file it wrote.
///
/// The state directory rather than a location of its own: it is where the
/// startup-recovery journal and the ranking history already live, so a failed
/// launch leaves its evidence beside the state it failed to use, and
/// [`per_user_state_dir`] remains the single place that decides where that is.
/// Appended, never truncated, because a launcher that fails every time is
/// diagnosed from the sequence. The stamp is whole seconds since the Unix
/// epoch, which distinguishes one launch from the next without this crate
/// growing a calendar.
fn append_startup_log(diagnostic: &str) -> Result<std::path::PathBuf, String> {
    use std::io::Write as _;

    let base =
        per_user_state_dir().ok_or_else(|| "no per-user state directory could be resolved".to_owned())?;
    std::fs::create_dir_all(&base).map_err(|error| format!("cannot create `{}`: {error}", base.display()))?;
    let path = base.join("startup.log");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| format!("cannot open `{}`: {error}", path.display()))?;
    writeln!(file, "[{stamp}] {diagnostic}")
        .map_err(|error| format!("cannot write `{}`: {error}", path.display()))?;
    Ok(path)
}

/// Shows `text` in a modal dialog: on Windows the only channel a GUI-subsystem
/// process has before it owns a window.
#[cfg(windows)]
fn show_startup_failure_dialog(text: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TASKMODAL,
    };

    let body = nul_terminated_utf16(text);
    let caption = nul_terminated_utf16("CriKey could not start");
    // SAFETY: both pointers address NUL-terminated UTF-16 buffers that outlive
    // the call. A null owner window is what a process with no window of its own
    // must pass, and `MB_TASKMODAL` with no owner therefore disables this
    // process's windows rather than an unrelated program's.
    #[allow(unsafe_code)]
    let _shown = unsafe {
        MessageBoxW(
            None,
            PCWSTR(body.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONERROR | MB_TASKMODAL | MB_SETFOREGROUND,
        )
    };
}

/// Encodes `text` the way `MessageBoxW` demands.
///
/// An interior NUL would end the string there and hide everything after it,
/// which on a path-bearing diagnostic is the half that matters, so it is
/// dropped rather than allowed to truncate the message. Filtering zero code
/// units is exactly that: a surrogate pair never contains one.
#[cfg(windows)]
fn nul_terminated_utf16(text: &str) -> Vec<u16> {
    text.encode_utf16()
        .filter(|unit| *unit != 0)
        .chain(std::iter::once(0))
        .collect()
}

/// No dialog off Windows. A desktop launch there still has an inherited stderr
/// when one was started from a terminal, and the `startup.log` entry covers the
/// launch that had none; standing up a second window system inside the failure
/// path of the first would be a worse thing to debug than the failure.
#[cfg(not(windows))]
fn show_startup_failure_dialog(_text: &str) {}

/// Creates `dir` (and parents) as a private, per-user directory. On unix the
/// leaf is forced to `0700` so a cache later imported by path can never be
/// world- or group-writable. Symlink leaves are rejected: following one would
/// secure a different directory than the configured trust root.
fn create_private_dir(dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("cannot create private directory `{}`: {error}", dir.display()))?;
    let metadata = std::fs::symlink_metadata(dir)
        .map_err(|error| format!("cannot inspect private directory `{}`: {error}", dir.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!(
            "private path `{}` is not a real directory",
            dir.display()
        ));
    }
    #[cfg(unix)]
    {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("cannot secure private directory `{}`: {error}", dir.display()))?;
    }
    Ok(())
}

/// The provider group a published row belongs to, used to merge the ranked,
/// legacy, modern and native row sets into one presented frame without one
/// clobbering another.
///
/// `Files` names no row group. The host's file search is ranked into the
/// catalog's own answer rather than appended after it, so its rows arrive as
/// part of the built-in group; what remains source-specific about it is only
/// whether it still owes this generation an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowSource {
    Builtin,
    Files,
    Legacy,
    Modern,
    Native,
}

/// The presented row set kept between UI turns, grouped by source so folding one
/// provider's asynchronous outcome never clobbers another's rows.
///
/// Drivers are submitted without base rows and only wake the host when their
/// own suggestion outcomes arrive. Per-source retention keeps one provider's
/// fold from clobbering another. New generations retire every retained group.
///
/// The ranked group is owned by the UI thread and includes catalog entries of
/// every owner, plus ranked file results. Suggestion groups contain only actual
/// suggestions, never an echoed snapshot of that ranked group.
#[derive(Debug, Default)]
struct RetainedRows {
    generation: Option<Generation>,
    /// The calculator's answer, which leads the frame because when a query
    /// parses as arithmetic the arithmetic is what was asked for. Its own group
    /// so that re-publishing the ranked rows — which is what a file answer
    /// does — cannot drop it.
    calculated: Vec<crikey_ui::ResultRow>,
    commands: Vec<crikey_ui::ResultRow>,
    alias_query: String,
    /// Deliberate Required-input target, not discovery or stored dispatch authority.
    explicit_input: Option<crikey_ui::ResultRow>,
    max_results: Option<usize>,
    /// The ranked answer: catalog items, and the file items merged into them.
    builtin: Vec<crikey_ui::ResultRow>,
    legacy: Vec<crikey_ui::ResultRow>,
    modern: Vec<crikey_ui::ResultRow>,
    native: Vec<crikey_ui::ResultRow>,
    builtin_pending: bool,
    files_pending: bool,
    legacy_pending: bool,
    modern_pending: bool,
    native_pending: bool,
}

impl RetainedRows {
    /// Final presentation follows the complete effective configuration, including
    /// command rows which do not pass through a provider's startup pipeline.
    fn configure(&mut self, store: &ConfigStore) -> bool {
        let limit = Some(pipeline_config_store(Some(store)).limits.max_items_per_query);
        let changed = self.max_results != limit;
        self.max_results = limit;
        changed
    }
    /// Prepares the retained set for `generation`, returning whether it is
    /// current-or-newer (and therefore worth folding). A NEWER generation drops
    /// every stale group first; the SAME generation keeps the groups; an OLDER
    /// (already-superseded) generation is ignored, so a late outcome that
    /// arrives after the UI moved on can never resurrect nor clobber the current
    /// generation's rows.
    fn begin(&mut self, generation: Generation) -> bool {
        match self.generation {
            Some(current) if generation < current => false,
            Some(current) if generation == current => true,
            _ => {
                *self = RetainedRows {
                    generation: Some(generation),
                    max_results: self.max_results,
                    explicit_input: self.explicit_input.take(),
                    ..RetainedRows::default()
                };
                true
            }
        }
    }

    /// The generation the presented rows belong to, which is the generation any
    /// selection made against them has to resolve under.
    fn generation(&self) -> Option<Generation> {
        self.generation
    }

    /// Refreshes the calculator's group, which leads the frame.
    fn set_calculated(&mut self, generation: Generation, rows: Vec<crikey_ui::ResultRow>) {
        if !self.begin(generation) {
            return;
        }
        self.calculated = rows;
    }

    /// Refreshes the ranked group.
    ///
    /// Called twice for one generation whenever a file answer lands: once for
    /// the catalog's own answer and again once the file items have been ranked
    /// into it. Pending is not a parameter for that reason — the second call
    /// says nothing new about who still owes an answer.
    fn set_builtin(&mut self, generation: Generation, rows: Vec<crikey_ui::ResultRow>) {
        if !self.begin(generation) {
            return;
        }
        self.builtin = rows;
    }
    fn set_commands(&mut self, generation: Generation, rows: Vec<crikey_ui::ResultRow>) {
        if self.begin(generation) {
            self.commands = rows;
        }
    }

    /// Records that a provider's answer is still outstanding for `generation`, so
    /// the merged frame stays marked pending until that outcome folds in.
    fn mark_pending(&mut self, generation: Generation, source: RowSource, pending: bool) {
        if !self.begin(generation) {
            return;
        }
        match source {
            RowSource::Builtin => self.builtin_pending = pending,
            RowSource::Files => self.files_pending = pending,
            RowSource::Legacy => self.legacy_pending = pending,
            RowSource::Modern => self.modern_pending = pending,
            RowSource::Native => self.native_pending = pending,
        }
    }

    /// Folds a driver's suggestion-only outcome. The caller identifies the
    /// source by the driver, not by a row's owner or display label.
    fn absorb(
        &mut self,
        generation: Generation,
        source: RowSource,
        rows: &[crikey_ui::ResultRow],
        pending: bool,
    ) {
        if !self.begin(generation) {
            return;
        }
        let own = rows.to_vec();
        match source {
            // Neither the host's own groups nor the file source publish rows
            // through this path; both are refreshed by the UI thread directly.
            RowSource::Builtin | RowSource::Files => {}
            RowSource::Legacy => self.legacy = own,
            RowSource::Modern => self.modern = own,
            RowSource::Native => self.native = own,
        }
        self.mark_pending(generation, source, pending);
    }

    /// Calculated rows lead and supersede every exact-owner/id copy. Ranked
    /// catalog-only rows follow, then suggestions in provider publication order.
    /// An exact-owner/id suggestion supersedes its catalog copy and payload.
    fn project_rows(
        &self,
        search: &SearchService,
        scope: Option<&crikey_ui::ScopeIdentity>,
    ) -> (Vec<crikey_ui::ResultRow>, Vec<crikey_ui::SectionHeader>) {
        // Explicit invocation is not discovery, including another owner's
        // retained (or unavailable) scope and a zero discovery result cap.
        if self.explicit_input.is_some() {
            return search.project_root_rows(self.merge_rows(), None, None);
        }
        if self.alias_query.is_empty() {
            return search.project_root_rows(self.merge_rows(), scope, self.max_results);
        }
        // Section grouping must not pull an ordinary row ahead of a prefix
        // alias, or a prefix ahead of an exact alias. Group each tier separately
        // while sharing the one final result budget.
        let mut tiers: [Vec<crikey_ui::ResultRow>; 3] = Default::default();
        for row in self.merge_rows() {
            let tier = row.command_state.as_ref().map_or(2, |state| {
                let mut tier = 2;
                for alias in &state.aliases {
                    let alias = alias.to_lowercase();
                    if alias == self.alias_query {
                        return 0;
                    }
                    if alias.starts_with(&self.alias_query) {
                        tier = 1;
                    }
                }
                tier
            });
            tiers[tier].push(row);
        }
        let mut rows = Vec::new();
        let mut headers = Vec::new();
        for tier in tiers {
            if tier.is_empty() || self.max_results.is_some_and(|limit| rows.len() == limit) {
                continue;
            }
            let limit = self.max_results.map(|limit| limit.saturating_sub(rows.len()));
            let (members, mut sections) = search.project_root_rows(tier, scope, limit);
            for section in &mut sections {
                section.row += rows.len();
            }
            rows.extend(members);
            headers.extend(sections);
        }
        (rows, headers)
    }
    fn merge_rows(&self) -> Vec<crikey_ui::ResultRow> {
        if let Some(row) = &self.explicit_input {
            return vec![row.clone()];
        }
        let mut rows = Vec::with_capacity(
            self.calculated.len()
                + self.builtin.len()
                + self.legacy.len()
                + self.modern.len()
                + self.native.len(),
        );
        let mut commands = std::collections::BTreeSet::new();
        rows.extend(
            self.commands
                .iter()
                .filter(|row| {
                    !self.alias_query.is_empty()
                        && row.command_state.as_ref().is_some_and(|state| {
                            state
                                .aliases
                                .iter()
                                .any(|alias| alias.to_lowercase().starts_with(&self.alias_query))
                        })
                })
                .filter(|row| match &row.target {
                    crikey_ui::ActionTarget::Command(reference) => commands.insert(reference.clone()),
                    _ => false,
                })
                .cloned(),
        );
        rows.extend(self.calculated.iter().cloned());
        rows.extend(
            self.builtin
                .iter()
                .filter(|catalog| {
                    !self
                        .legacy
                        .iter()
                        .chain(&self.modern)
                        .chain(&self.native)
                        .chain(&self.calculated)
                        .any(|suggestion| suggestion.target == catalog.target)
                })
                .cloned(),
        );
        rows.extend(
            self.legacy
                .iter()
                .chain(&self.modern)
                .chain(&self.native)
                .filter(|suggestion| {
                    !self
                        .calculated
                        .iter()
                        .any(|calculated| calculated.target == suggestion.target)
                })
                .cloned(),
        );
        rows.extend(
            self.commands
                .iter()
                .filter(|row| match &row.target {
                    crikey_ui::ActionTarget::Command(reference) => commands.insert(reference.clone()),
                    crikey_ui::ActionTarget::Result { .. } => false,
                })
                .cloned(),
        );
        rows
    }

    /// Whether any source still has work outstanding for the retained generation.
    fn pending(&self) -> bool {
        self.builtin_pending
            || self.files_pending
            || self.legacy_pending
            || self.modern_pending
            || self.native_pending
    }
}

/// Ranks one file-search outcome into the answer and refreshes the retained
/// rows from it.
///
/// This is where the launcher stopped concatenating. The file items go through
/// the same matcher, the same history signals and the same ranker as the
/// catalog's, so a file whose name the query is a prefix of outranks an
/// application the query merely appears inside — which no amount of appending
/// after the catalog could ever produce. Republishing the whole ranked group is
/// the point: the file rows are *in* it, at whatever position they earned.
///
/// The pending mark comes off either way. A generation the merge refuses is one
/// the retained rows have already moved past, and `mark_pending` ignores it.
fn absorb_file_items(
    search: &mut SearchService,
    retained: &mut RetainedRows,
    owner: &PluginId,
    outcome: file_provider::FileOutcome,
) {
    if search.merge_query_items(outcome.generation, owner, outcome.items) {
        retained.set_builtin(outcome.generation, search.result_rows());
    }
    retained.mark_pending(outcome.generation, RowSource::Files, outcome.pending);
}

fn application_provider_policy() -> PluginPolicy {
    PluginPolicy {
        profile: SchedulingProfile::Modern,
        debounce: DebouncePolicy {
            debounce_ms: 0,
            maximum_wait_ms: None,
            leading_edge: true,
            trailing_edge: true,
            minimum_query_length: 0,
        },
        activation: ActivationPolicy {
            supports_empty_query: true,
            prefixes: Vec::new(),
            keywords: Vec::new(),
            patterns: Vec::new(),
        },
        max_concurrent_requests: 1,
        queue_policy: QueuePolicy::ReplaceOldest,
        queue_capacity: 1,
    }
}

/// One admission edge for ordinary queries and deliberately opened command input.
/// Never advance SearchService without advancing its catalog pipeline as well.
fn admit_root_query(
    search: &mut SearchService,
    pipeline: &mut QueryPipeline,
    owner: &PluginId,
    model: &mut LauncherViewModel,
    retained: &mut RetainedRows,
    query: &str,
    now: u64,
) -> Result<(Generation, Result<(), String>), String> {
    let generation = search.submit_query(query).map_err(|error| error.to_string())?;
    model.begin_generation(generation);
    retained.begin(generation);
    let catalog = if let Some(scope) = model.selected_scope() {
        let scoped_generation =
            pipeline.keystroke_scoped(query, now, Some(crikey_app::root_scope_from_identity(scope)));
        let tick = pipeline.tick(now);
        for cancellation in tick.cancellations {
            let _ = pipeline.complete(&cancellation.plugin, cancellation.generation, now);
        }
        retained.set_builtin(generation, search.result_rows());
        retained.mark_pending(generation, RowSource::Builtin, false);
        if scoped_generation == generation {
            Ok(())
        } else {
            Err("pipeline and search generations differ".into())
        }
    } else {
        prepare_catalog_rows(search, pipeline, owner, query, generation, now, retained)
    };
    Ok((generation, catalog))
}

/// The ranked catalog includes plugin-owned items. Only the host-owned subset
/// passes through the builtin scheduler; presentation keeps the complete ranked
/// answer and its original owners, highlights and shared row payloads.
fn prepare_catalog_rows(
    search: &SearchService,
    pipeline: &mut QueryPipeline,
    owner: &PluginId,
    query: &str,
    generation: Generation,
    now: u64,
    retained: &mut RetainedRows,
) -> Result<(), String> {
    let items = search
        .results()
        .iter()
        .filter(|hit| hit.item.plugin_id == *owner)
        // This synchronous producer already holds ranked results. Respect both
        // aggregate quotas before copying/enqueuing, not after boundary refusal.
        .take(
            pipeline
                .max_items_per_query()
                .min(pipeline.max_items_per_plugin_per_query()),
        )
        .map(|hit| hit.item.clone())
        .collect();
    let result = drive_application_provider(pipeline, owner, query, items, now).and_then(|frame| {
        if frame.generation != generation {
            Err("pipeline and search generations differ".to_owned())
        } else {
            Ok(frame)
        }
    });
    retained.set_builtin(generation, search.result_rows());
    // A failed synchronous request cannot still owe an asynchronous answer.
    retained.mark_pending(
        generation,
        RowSource::Builtin,
        result.as_ref().is_ok_and(|frame| frame.pending_plugins),
    );
    result.map(|_| ())
}

fn drive_application_provider(
    pipeline: &mut QueryPipeline,
    owner: &PluginId,
    query: &str,
    items: Vec<Item>,
    now: u64,
) -> Result<ViewModel, String> {
    let mut items = items;
    items.truncate(
        pipeline
            .max_items_per_query()
            .min(pipeline.max_items_per_plugin_per_query()),
    );
    let generation = pipeline.keystroke(query, now);
    let tick = pipeline.tick(now);
    let mut errors: Vec<String> = tick.errors.iter().map(|error| format!("{error:?}")).collect();

    for cancellation in tick.cancellations {
        let _ = pipeline.complete(&cancellation.plugin, cancellation.generation, now);
    }

    let mut items = Some(items);
    let mut delivered_current = false;
    for request in tick.dispatches {
        if request.plugin != *owner {
            continue;
        }
        if request.generation != generation {
            let _ = pipeline.complete(&request.plugin, request.generation, now);
            continue;
        }
        let Some(batch_items) = items.take() else {
            let _ = pipeline.complete(&request.plugin, request.generation, now);
            continue;
        };
        // Split to the aggregator's ceiling. A batch above it is refused
        // whole -- not truncated -- and a refused batch leaves the request
        // unsettled, so the frame never presents and the launcher keeps
        // saying "Providers are still responding" until the next keystroke.
        // Selection admits up to `max_items_per_plugin_per_query` (250) while
        // one batch may carry `max_items_per_batch` (50), so any common letter
        // typed against a real Start Menu exceeded it.
        let ceiling = pipeline.max_items_per_batch().max(1);
        let batch_count = batch_items.len().div_ceil(ceiling).max(1);
        delivered_current = true;
        for (index, chunk) in batch_items.chunks(ceiling).enumerate() {
            // Only the last chunk ends the stream: a `Final` in the middle
            // would terminate it and every later chunk would be refused as
            // arriving after the end.
            let state = if index + 1 == batch_count {
                BatchState::Final
            } else {
                BatchState::Partial
            };
            if let Err(error) = pipeline.deliver(
                ResultBatch {
                    generation: request.generation,
                    plugin: request.plugin.clone(),
                    state,
                    items: chunk.to_vec(),
                },
                now,
            ) {
                errors.push(format!("{error:?}"));
                delivered_current = false;
            }
        }
        // An empty result set still owes the pipeline a terminal batch, or the
        // request stays outstanding exactly as an over-large one did.
        if batch_items.is_empty() {
            if let Err(error) = pipeline.deliver(
                ResultBatch {
                    generation: request.generation,
                    plugin: request.plugin.clone(),
                    state: BatchState::Final,
                    items: Vec::new(),
                },
                now,
            ) {
                errors.push(format!("{error:?}"));
                delivered_current = false;
            }
        }
        let _ = pipeline.complete(&request.plugin, request.generation, now);
    }

    // Drained, not merely presented: every chunk delivered above is already in
    // hand, and leaving any of it queued leaves the request unsettled.
    let frame = pipeline.present_drained(now);
    errors.extend(pipeline.take_errors().iter().map(|error| format!("{error:?}")));
    if !delivered_current || !errors.is_empty() {
        pipeline.abort_request(owner, generation, now);
        return Err(format!(
            "synchronous request did not settle: {}",
            errors.join("; ")
        ));
    }
    frame
        .filter(|frame| frame.generation == generation && !frame.pending_plugins)
        .ok_or_else(|| {
            pipeline.abort_request(owner, generation, now);
            "synchronous request produced no settled current frame".to_owned()
        })
}

/// Routes a `crikey dev` invocation.
fn dev(args: &[String]) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") if args.len() == 1 => {
            print!("{DEV_USAGE}");
            ExitCode::SUCCESS
        }
        Some("benchmark") => benchmark(&args[1..]),
        Some("run") => modern_commands::run(&args[1..]),
        Some("test") => modern_commands::test(&args[1..]),
        Some("trace-query") => dev_commands::trace_query(&args[1..]),
        Some("simulate-typing") => dev_commands::simulate_typing(&args[1..]),
        Some("test-legacy-compat") => legacy_commands::test_legacy_compat(&args[1..]),
        Some("inspect-catalog") => legacy_commands::inspect_catalog(&args[1..]),
        Some("compatibility-report") => legacy_commands::compatibility_report(&args[1..]),
        Some("inspect-protocol") => native_commands::inspect_protocol(&args[1..]),
        Some("measure-activation") => activation_commands::measure_activation(&args[1..]),
        Some(other) => {
            eprintln!("crikey: unknown dev subcommand `{other}`\n\n{DEV_USAGE}");
            ExitCode::from(64) // EX_USAGE
        }
        None => {
            eprintln!("crikey: `dev` needs a subcommand\n\n{DEV_USAGE}");
            ExitCode::from(64) // EX_USAGE
        }
    }
}

// ---------------------------------------------------------------------------
// dev benchmark
// ---------------------------------------------------------------------------

/// Usage for `crikey dev benchmark`.
///
/// Built rather than written out, so the documented default is the constant the
/// command actually uses. A usage line free to drift from the code is worse
/// than none: it is read as authoritative and cannot be checked.
fn benchmark_usage() -> String {
    format!(
        "\
crikey dev benchmark - measure the catalog path end to end (spec 25.1)

USAGE:
    crikey dev benchmark [--items N]

OPTIONS:
    --items N    Synthetic items to build, persist, reload and query
                 (default: {STRESS_CATALOG_SIZE}, the stress scale of spec 25.1)
    -h, --help   Print this message and measure nothing

Writes one `key=value` line per reported field to stdout, and exits non-zero if
the run did not measure the requested workload. The harness measures the archive
the launcher ships and nothing else: it produces no figure for any alternative
serialization format, because this workspace implements none to measure.
"
    )
}

/// What a parsed `crikey dev benchmark` argument list asks for.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    /// Run the harness over this many synthetic items.
    Run(usize),
    /// Print the command's own usage and measure nothing.
    Usage,
}

/// Parses `crikey dev benchmark` arguments.
///
/// Only the item count is configurable, in both `--items N` and `--items=N`
/// spelling, and an unrecognized argument is refused rather than ignored: a
/// benchmark that silently discards half its invocation reports figures for a
/// workload nobody asked for. A repeated option takes its last value, as every
/// other tool does.
fn parse_benchmark_args(args: &[String]) -> Result<Request, String> {
    let mut items = STRESS_CATALOG_SIZE;
    let mut help = false;
    let mut remaining = args.iter();

    while let Some(arg) = remaining.next() {
        let value = match arg.as_str() {
            "-h" | "--help" => {
                help = true;
                continue;
            }
            "--items" => remaining.next().ok_or("`--items` needs a value")?.as_str(),
            other => other
                .strip_prefix("--items=")
                .ok_or_else(|| format!("unrecognized `dev benchmark` argument `{other}`"))?,
        };
        items = value
            .parse::<usize>()
            .map_err(|_| format!("`--items` needs a whole number of items, got `{value}`"))?;
    }

    if help {
        return Ok(Request::Usage);
    }
    if items == 0 {
        return Err("`--items` must be at least 1: an empty catalog measures nothing".to_owned());
    }
    Ok(Request::Run(items))
}

/// Runs the catalog benchmark harness and prints what it measured.
fn benchmark(args: &[String]) -> ExitCode {
    let items = match parse_benchmark_args(args) {
        Ok(Request::Usage) => {
            print!("{usage}", usage = benchmark_usage());
            return ExitCode::SUCCESS;
        }
        Ok(Request::Run(items)) => items,
        Err(message) => {
            eprintln!("crikey: {message}\n\n{usage}", usage = benchmark_usage());
            return ExitCode::from(64); // EX_USAGE
        }
    };

    let config = BenchmarkConfig {
        items,
        queries: BENCHMARK_QUERIES,
        top_k: BENCHMARK_TOP_K,
    };
    let report = run_catalog_benchmark(&config);

    // Printed before the verdict. A run that measured the wrong thing is still
    // evidence about what it measured, and stdout is where that record lives.
    print!("{lines}", lines = report_lines(&config, &report));

    match measurement_failure(&config, &report) {
        None => ExitCode::SUCCESS,
        Some(reason) => {
            eprintln!("crikey: the benchmark did not measure the requested workload: {reason}");
            ExitCode::from(70) // EX_SOFTWARE
        }
    }
}

/// The report as `key=value` lines, one per field.
///
/// The report is destructured rather than read field by field, so a field added
/// to [`BenchmarkReport`] stops this compiling instead of quietly going
/// unprinted. The workload is recorded alongside it because a percentile means
/// nothing without the query count it was drawn from, and a saved run has to
/// stay readable without the command line that produced it.
///
/// Every value is a bare decimal integer or the archive label, so no field ever
/// needs quoting and splitting on the first `=` is a complete reader.
fn report_lines(config: &BenchmarkConfig, report: &BenchmarkReport) -> String {
    let BenchmarkReport {
        format,
        items,
        unique_items,
        build_nanos,
        store_nanos,
        load_nanos,
        query_nanos_p50,
        query_nanos_p95,
        matched_total,
        candidates_examined,
        prefix_samples,
        prefix_latencies,
        archive_bytes,
        peak_rss_bytes_after_load,
        peak_rss_bytes_after_query,
        resident_bytes_after_load,
    } = report;

    let mut rendered = format!(
        "format={format}\n\
         config_items={config_items}\n\
         config_queries={config_queries}\n\
         config_top_k={config_top_k}\n\
         items={items}\n\
         unique_items={unique_items}\n\
         build_nanos={build_nanos}\n\
         store_nanos={store_nanos}\n\
         load_nanos={load_nanos}\n\
         query_nanos_p50={query_nanos_p50}\n\
         query_nanos_p95={query_nanos_p95}\n\
         matched_total={matched_total}\n\
         candidates_examined={candidates_examined}\n\
         prefix_samples={prefix_samples}\n\
         archive_bytes={archive_bytes}\n\
         peak_rss_bytes_after_load={peak_rss_bytes_after_load}\n\
         peak_rss_bytes_after_query={peak_rss_bytes_after_query}\n\
         resident_bytes_after_load={resident_bytes_after_load}\n",
        config_items = config.items,
        config_queries = config.queries,
        config_top_k = config.top_k,
    );
    for PrefixLatency {
        prefix_chars,
        samples,
        nanos_p50,
        nanos_p95,
        candidates_examined,
    } in prefix_latencies
    {
        rendered.push_str(&format!(
            "prefix_{prefix_chars}_samples={samples}\n\
             prefix_{prefix_chars}_nanos_p50={nanos_p50}\n\
             prefix_{prefix_chars}_nanos_p95={nanos_p95}\n\
             prefix_{prefix_chars}_candidates_examined={candidates_examined}\n"
        ));
    }
    rendered
}

/// Why the report does not describe the workload that was asked for, if it does
/// not.
///
/// The harness never fails loudly: a cache root it could not write answers with
/// an empty reload rather than a panic, which is right for a library and wrong
/// for a command whose entire output is then a column of figures describing
/// nothing. Only the round trip is checked, because that is the only part a
/// caller can state up front — nothing here is a latency or memory verdict.
fn measurement_failure(config: &BenchmarkConfig, report: &BenchmarkReport) -> Option<String> {
    if report.items != config.items {
        return Some(format!(
            "the persisted round trip returned {returned} of {asked} items",
            returned = report.items,
            asked = config.items,
        ));
    }
    if report.unique_items != config.items {
        return Some(format!(
            "the reloaded catalog holds {unique} distinct ids for {asked} items",
            unique = report.unique_items,
            asked = config.items,
        ));
    }
    if report.matched_total == 0 {
        return Some("the queries matched nothing, so the query phase timed an empty index".to_owned());
    }
    None
}

/// Consume frozen evidence on every terminal completion, crediting only success.
/// A route-open reply has its own request ID and cannot credit the invocation twice.
fn take_success_learning(
    completion: &crikey_app::PluginActionCompletion,
    commands: &mut std::collections::BTreeMap<crikey_app::ActionRequestId, crikey_app::CommandLearning>,
    ordinary: &mut std::collections::BTreeMap<crikey_app::ActionRequestId, crikey_app::SelectionLearning>,
    typed_items: &mut std::collections::BTreeMap<crikey_app::ActionRequestId, Item>,
    time: impl FnOnce() -> u64,
) -> Option<command_history::Learning> {
    let command = commands.remove(&completion.request_id);
    let ordinary = ordinary.remove(&completion.request_id);
    let typed_item = typed_items.remove(&completion.request_id);
    if !matches!(
        &completion.outcome,
        Ok(ActionEffect::Completed
            | ActionEffect::ShowPage { .. }
            | ActionEffect::Navigate { .. }
            | ActionEffect::Typed(crikey_core::structured_arguments::SubmissionOutcome::Completed))
    ) {
        return None;
    }
    if let Some(command) = command {
        Some(command_history::Learning::Command(command, time()))
    } else if let Some(ordinary) = ordinary {
        Some(command_history::Learning::Ordinary(ordinary, time()))
    } else {
        typed_item.map(|item| command_history::Learning::ItemSelection(item, time()))
    }
}

fn publish_learning(
    learning: command_history::Learning,
    search: &mut SearchService,
    writer: &command_history::HistoryWorker,
    reset_pending: bool,
    deferred: &mut Vec<command_history::Learning>,
) -> Result<(), String> {
    if reset_pending {
        deferred.push(learning);
        return Ok(());
    }
    learning.publish(search).map_err(str::to_owned)?;
    writer.save(search.selection_history_snapshot())
}

// Catalog contents and executable declarations are independent discovery inputs.
// In particular, a legacy publication need not change the command registry.
fn accept_catalog_build(
    search: &mut SearchService,
    build: crikey_app::CatalogBuild,
    ordinary_catalog_state: &mut crikey_app::OrdinaryProviderState,
) -> Result<usize, crikey_catalog::CatalogError> {
    let count = build.publish(search)?;
    *ordinary_catalog_state = crikey_app::OrdinaryProviderState::Pending;
    Ok(count)
}

fn apply_remote_catalog(
    remote: &mut RemoteCatalogService,
    search: &mut SearchService,
    now: u64,
    ordinary_catalog_state: &mut crikey_app::OrdinaryProviderState,
) -> (Vec<crikey_app::RemoteReport>, bool) {
    let reports = remote.apply(search, now);
    let published = reports
        .iter()
        .any(|report| matches!(report, crikey_app::RemoteReport::Published { .. }));
    if published {
        *ordinary_catalog_state = crikey_app::OrdinaryProviderState::Pending;
    }
    (reports, published)
}

fn root_command_is_current(
    model: &LauncherViewModel,
    retained: &RetainedRows,
    catalog_query_refresh: bool,
    view: crikey_ui::ViewId,
    generation: Generation,
    query: &str,
    active_query: &str,
) -> bool {
    !catalog_query_refresh
        && model.view() == Some((view, crikey_ui::ViewKind::RootList))
        && retained.generation() == Some(generation)
        && query == active_query
}

fn take_root_input_refresh(model: &mut LauncherViewModel, discovery_changed: &mut bool) -> Option<String> {
    let query = model.take_query_refresh().or_else(|| {
        if *discovery_changed {
            model.refresh_root_query()
        } else {
            None
        }
    });
    if query.is_some() {
        *discovery_changed = false;
    }
    query
}

fn submit_root_providers(
    modern: &ModernDriver,
    native: &NativeDriver,
    context: ProviderQueryContext<'_>,
    scope: Option<crikey_app::RootScope>,
) -> (bool, bool) {
    // Admission publishes this generation's exact provider census even for an
    // empty runtime. A missing/stale summary is never evidence of no providers.
    let modern_submitted = modern
        .submit_scoped(context, Vec::new(), false, scope.clone())
        .is_ok();
    let native_submitted = native.submit_scoped(context, Vec::new(), false, scope).is_ok();
    (
        modern.has_plugins() && modern_submitted,
        native.has_plugins() && native_submitted,
    )
}

fn compose_fallback_search(
    query: &str,
    view: crikey_ui::ViewId,
    generation: Generation,
    catalog: crikey_app::OrdinaryProviderState,
    summaries: &[Option<crikey_app::OrdinarySearchSummary>],
) -> Option<crikey_app::FallbackSearch> {
    let mut states = vec![catalog];
    for summary in summaries {
        match summary {
            Some(summary) if summary.view == view.get() && summary.generation == generation => {
                states.extend(summary.providers.iter().map(|provider| provider.state));
            }
            _ => states.push(crikey_app::OrdinaryProviderState::Pending),
        }
    }
    let mut search = crikey_app::FallbackSearch::new(query.to_owned(), states.len()).ok()?;
    for (index, state) in states.into_iter().enumerate() {
        search.update(index, state).ok()?;
    }
    Some(search)
}

fn publish_root_rows(
    search: &SearchService,
    configuration: Option<&ConfigStore>,
    retained: &mut RetainedRows,
    model: &mut LauncherViewModel,
    generation: Generation,
    query: &str,
    fallback: Option<&crikey_app::FallbackSearch>,
) {
    if let Some(target) = retained.explicit_input.as_ref().map(|row| row.target.clone()) {
        // Refresh presentation from the registry, but never run discovery or cap
        // an explicitly requested input target (including hidden declarations).
        retained.explicit_input = search
            .command_management_rows()
            .into_iter()
            .find(|row| row.target == target);
    }
    let home = configuration
        .and_then(|store| store.get("launcher.command-home"))
        .unwrap_or("compact");
    let mut context = crikey_app::CommandCompositionContext::root(generation, query);
    context.compact = home == "compact";
    context.include_favorites = matches!(home, "favorites" | "favorites-and-recent");
    context.include_recent = matches!(home, "recent" | "favorites-and-recent");
    context.fallback = if model.selected_scope().is_none() {
        fallback
    } else {
        None
    };
    retained.set_commands(generation, search.compose_command_rows(context));
    retained.alias_query = query.trim().to_lowercase();
    publish_projected_rows(search, retained, model, generation);
}

fn publish_projected_rows(
    search: &SearchService,
    retained: &RetainedRows,
    model: &mut LauncherViewModel,
    generation: Generation,
) {
    if !model.admits_root_generation(generation) || retained.generation() != Some(generation) {
        return;
    }
    let mut choices = search.root_scope_choices();
    let scope = model.selected_scope().cloned();
    if let Some(scope) = &scope {
        if search.resolve_root_scope(scope).is_none() {
            model.set_navigation_notice(
                "Selected scope is unavailable. Choose All or another scope explicitly.".into(),
            );
        } else {
            // A dynamic declaration lease survives executable-generation retirement.
            // Fresh memberships may advance generation, never owner or producer.
            for choice in &mut choices {
                if choice.identity.owner == scope.owner
                    && choice.identity.id == scope.id
                    && matches!((&scope.source, &choice.identity.source),
                        (crikey_ui::PublicationIdentity::Suggestion { producer: selected, .. },
                         crikey_ui::PublicationIdentity::Suggestion { producer: current, .. }) if selected == current)
                {
                    choice.identity = scope.clone();
                }
            }
            if !choices.iter().any(|choice| &choice.identity == scope) {
                let label = model.selected_scope_choice().map_or_else(
                    || format!("{} — {}", scope.owner.0, scope.id.0),
                    |choice| choice.label.clone(),
                );
                choices.push(crikey_ui::ScopeChoice {
                    identity: scope.clone(),
                    label,
                });
            }
        }
    }
    let (rows, headers) = retained.project_rows(search, scope.as_ref());
    let actionless = rows
        .iter()
        .filter_map(|row| {
            let crikey_ui::ActionTarget::Result { owner, item } = &row.target else {
                return None;
            };
            (row.default_action.is_none()
                && row.alternate_actions.is_empty()
                && (search
                    .root_result_binding(owner, item, None, row.source.as_ref())
                    .is_some()
                    || search
                        .root_actionless_source(owner, item, row.source.as_ref())
                        .is_some()))
            .then(|| crikey_core::structured_arguments::OwnedItem {
                owner: owner.clone(),
                item: item.clone(),
            })
        })
        .collect();
    model.set_root_presentation(generation, choices, headers, actionless);
    model.publish(generation, rows, retained.pending());
}

// Correlation only: current query, selection, scope and drafts remain in P3.
type PendingViewRequests =
    std::collections::BTreeMap<crikey_app::ActionRequestId, (PluginId, u64, crikey_ui::ViewId, u64)>;

fn pending_standard_refresh<'a>(
    pending: &'a PendingViewRequests,
    owner: &PluginId,
    producer: u64,
    view: crikey_ui::ViewId,
) -> Option<&'a crikey_app::ActionRequestId> {
    pending
        .iter()
        .find_map(|(id, (target_owner, target_producer, target_view, _))| {
            (target_owner == owner && *target_producer == producer && *target_view == view).then_some(id)
        })
}

fn coalesce_standard_refresh(
    pending: &PendingViewRequests,
    latest: &mut Option<(crikey_ui::ViewId, crikey_core::structured_view::ViewRefreshReason)>,
    view: crikey_ui::ViewId,
    reason: crikey_core::structured_view::ViewRefreshReason,
) -> bool {
    if pending.values().any(|(_, _, target, _)| *target == view) {
        *latest = Some((view, reason));
        true
    } else {
        false
    }
}

fn begin_standard_refresh(
    search: &SearchService,
    model: &mut LauncherViewModel,
    pending: &mut PendingViewRequests,
    intent: u64,
    mut request: crikey_core::structured_view::ViewRequest,
) {
    let (Some(surface), Some((view, _))) = (model.standard_surface().cloned(), model.view()) else {
        return;
    };
    request.previous_revision = Some(surface.context.revision);
    model.set_standard_refresh_pending(true);
    match search.request_view(&surface.owner, surface.producer, request) {
        Ok(id) => {
            pending.insert(id, (surface.owner.clone(), surface.producer, view, intent));
        }
        Err(_) => {
            search.retire_view(&surface.owner, surface.context.session);
            model.standard_unavailable();
        }
    }
}

fn command_advances_activity(command: &crikey_ui::UiCommand) -> bool {
    !matches!(
        command,
        crikey_ui::UiCommand::SetLogicalScroll { .. } | crikey_ui::UiCommand::ResizePage { .. }
    )
}

fn apply_native_command(
    model: &mut LauncherViewModel,
    retained: &mut RetainedRows,
    hotkey_intent: &mut u64,
    command: crikey_ui::UiCommand,
) -> Option<UiEffect> {
    if command_advances_activity(&command) {
        *hotkey_intent = hotkey_intent.checked_add(1).expect("shortcut intent exhausted");
    }
    if matches!(
        &command,
        crikey_ui::UiCommand::SetQuery(_)
            | crikey_ui::UiCommand::Cancel
            | crikey_ui::UiCommand::Back
            | crikey_ui::UiCommand::Dismiss
            | crikey_ui::UiCommand::OpenSettings
            | crikey_ui::UiCommand::CloseSettings
    ) {
        retained.explicit_input = None;
    }
    model.apply(command)
}

#[cfg(test)]
mod native_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use crikey_core::ItemId;
    #[cfg(target_os = "linux")]
    use crikey_plugin_model::Permissions;

    fn args(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// A runtime that accepts every page and counts the closes, so a test can
    /// tell "never opened" apart from "opened and rolled back".
    #[derive(Default)]
    struct PageRuntime {
        opens: std::sync::Mutex<u32>,
        closes: std::sync::Mutex<u32>,
        inputs: std::sync::Mutex<Vec<crikey_core::PageInput>>,
        roots: std::sync::Mutex<crikey_app::RootSourceLedger>,
    }

    impl crikey_app::PluginActionExecutor for PageRuntime {
        fn root_presentations(&self) -> Vec<crikey_app::RootPresentationSnapshot> {
            self.roots.lock().unwrap().snapshots()
        }

        fn root_scope_current(&self, scope: &crikey_app::RootScope) -> bool {
            self.roots.lock().unwrap().scope_current(scope)
        }

        fn submit_plugin_action(
            &self,
            _plugin: &PluginId,
            _item: &crikey_core::Item,
            _action_id: &crikey_core::ActionId,
            _argument: Option<&str>,
        ) -> crikey_core::Result<crikey_app::ActionRequestId> {
            Err(crikey_core::CoreError::Invalid("not used".to_owned()))
        }

        fn open_plugin_page(
            &self,
            _plugin: &PluginId,
            _page_id: &str,
            _width: u32,
            _height: u32,
            _palette: crikey_core::PagePalette,
        ) -> crikey_core::Result<()> {
            *self.opens.lock().expect("stub state") += 1;
            Ok(())
        }

        fn close_plugin_page(&self) {
            *self.closes.lock().expect("stub state") += 1;
        }

        fn send_plugin_page_input(&self, input: crikey_core::PageInput) -> crikey_core::Result<()> {
            self.inputs.lock().expect("stub state").push(input);
            Ok(())
        }
    }

    fn stamp_publication(
        runtime: &PageRuntime,
        source: &crikey_app::RootSource,
        rows: &mut [crikey_ui::ResultRow],
    ) {
        let snapshot = runtime
            .roots
            .lock()
            .unwrap()
            .snapshots()
            .into_iter()
            .find(|snapshot| &snapshot.source == source)
            .unwrap();
        for row in rows {
            let source = row.source.as_mut().unwrap();
            let membership = snapshot
                .presentation
                .items
                .iter()
                .find(|item| item.target.item == source.item);
            let section = membership
                .and_then(|item| item.section.as_ref())
                .and_then(|id| {
                    snapshot
                        .presentation
                        .sections
                        .iter()
                        .find(|section| &section.id == id)
                })
                .map(|section| Arc::new(section.clone()));
            source.kind = crikey_ui::ResultSourceKind::Publication(crikey_ui::ResultPublication {
                identity: crikey_app::root_publication_identity(&snapshot.source),
                section,
                scopes: membership.map_or_else(Arc::default, |item| item.scopes.clone().into()),
            });
        }
    }

    #[derive(Default)]
    struct RegisteredHotkeys {
        held: std::collections::BTreeSet<String>,
        handler: Option<crikey_platform::HotkeyActivationHandler>,
    }

    struct SharedRegisteredHotkeys(Arc<std::sync::Mutex<RegisteredHotkeys>>);
    impl crikey_platform::HotkeyService for SharedRegisteredHotkeys {
        fn register(&mut self, binding: &crikey_platform::HotkeyBinding) -> crikey_core::Result<()> {
            self.0.lock().unwrap().held.insert(binding.accelerator.clone());
            Ok(())
        }
        fn unregister(&mut self, binding: &crikey_platform::HotkeyBinding) -> crikey_core::Result<()> {
            assert!(self.0.lock().unwrap().held.remove(&binding.accelerator));
            Ok(())
        }
        fn set_activation_handler(&mut self, handler: Option<crikey_platform::HotkeyActivationHandler>) {
            self.0.lock().unwrap().handler = handler;
        }
    }

    fn emit_registered_hotkey(resources: &std::sync::Mutex<RegisteredHotkeys>, key: &str) {
        let resources = resources.lock().unwrap();
        assert!(
            resources.held.contains(key),
            "only a physically registered callback is delivered"
        );
        resources.handler.as_ref().unwrap()(&crikey_platform::HotkeyBinding {
            accelerator: key.into(),
        });
    }

    fn complete_hotkeys(
        hotkeys: &crikey_app::CommandHotkeys,
        wakes: &std::sync::mpsc::Receiver<()>,
    ) -> crikey_app::ReconcileReport {
        loop {
            if let Some(report) = hotkeys.take_report() {
                return report;
            }
            wakes.recv_timeout(Duration::from_secs(3)).unwrap();
        }
    }

    fn hotkey_test_directories(scratch: &Scratch) -> StandardDirectories {
        use crikey_platform::{DirectoryConvention, DirectoryEnvironment};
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
        .fold(DirectoryEnvironment::new(), |environment, key| {
            environment.set(key, scratch.path.as_os_str())
        });
        StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap()
    }

    #[test]
    fn failed_preference_worker_startup_keeps_default_launcher_registered_and_reopenable() {
        use std::sync::{mpsc, Mutex};
        for unreadable in [false, true] {
            let scratch = Scratch::new("launcher-config-fault");
            let directories = hotkey_test_directories(&scratch);
            let path = scratch.path.join("config.toml");
            if unreadable {
                std::fs::create_dir(&path).unwrap();
            } else {
                std::fs::write(&path, "[invalid").unwrap();
            }
            assert!(LauncherConfiguration::load_store(&directories, &[]).is_err());
            let mut search = SearchService::new(App::new());
            let resources = Arc::new(Mutex::new(RegisteredHotkeys::default()));
            let backend = Arc::clone(&resources);
            let (wake, wakes) = mpsc::channel();
            let mut hotkeys = crikey_app::CommandHotkeys::new(
                move || Ok(Box::new(SharedRegisteredHotkeys(backend))),
                move || {
                    let _ = wake.send(());
                },
            );
            let activation = crikey_app::launcher_settings::configured_hotkey(None);
            let mut inputs = HotkeyInputs::new(&search);
            inputs.reconcile(
                &hotkeys,
                &search.command_snapshot(),
                &search.command_preferences_snapshot(),
                activation.clone(),
                None,
            );
            let (preference_wake, preference_wakes) = mpsc::channel();
            let worker = command_preferences::PreferenceWorker::spawn(
                search.command_preferences_store(),
                None,
                directories,
                Vec::new(),
                None,
                (Vec::new(), std::collections::BTreeMap::new()),
                move || {
                    let _ = preference_wake.send(());
                },
            )
            .unwrap();
            // The real worker's failed initial load is already queued before
            // the first launcher callback, the cold ordering that lost the grab.
            preference_wakes.recv_timeout(Duration::from_secs(3)).unwrap();
            let failed = worker.take().unwrap();
            assert_eq!(failed.state, command_preferences::CompletionState::Unavailable);
            assert!(failed.config.is_none() && failed.preferences.is_none());
            assert!(failed.report.is_some(), "the fault is not suppressed");
            inputs.reconcile(
                &hotkeys,
                &search.command_snapshot(),
                &search.command_preferences_snapshot(),
                activation.clone(),
                Some(false),
            );
            let report = complete_hotkeys(&hotkeys, &wakes);
            let key = crikey_platform::Accelerator::parse(&activation)
                .unwrap()
                .canonical();
            assert_eq!(
                report.bindings[&crikey_app::BindingOwner::Launcher]
                    .active
                    .as_deref(),
                Some(key.as_str())
            );
            assert_eq!(
                resources.lock().unwrap().held,
                std::collections::BTreeSet::from([key.clone()])
            );

            let mut model = LauncherViewModel::new();
            let mut web = web_page_runtime();
            model.activate();
            assert_eq!(
                model.apply(crikey_ui::UiCommand::Dismiss),
                Some(UiEffect::Dismissed)
            );
            emit_registered_hotkey(&resources, &key);
            let receipt = hotkeys.drain_events().pop().unwrap();
            assert_eq!(
                hotkeys.resolve_event(
                    &receipt,
                    &search.command_snapshot(),
                    &search.command_preferences_snapshot()
                ),
                Some(crikey_app::HotkeyDispatch::Launcher)
            );
            // Consume the production Activated handler after the toggle request;
            // this is model/registration coverage, not a native-session claim.
            let mut prepared = false;
            finish_launcher_activation(&mut search, &mut model, &mut web, &mut prepared);
            assert!(model.frame().is_some(), "the dismissed launcher can reopen");
            if unreadable {
                assert!(path.is_dir(), "startup must not replace the unavailable source");
            } else {
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "[invalid");
            }
            assert!(hotkeys.shutdown().is_empty());
        }
    }

    #[test]
    fn healthy_preference_startup_submits_one_unchanged_launcher_approval_and_retains_its_terminal() {
        use std::sync::{mpsc, Mutex};

        struct InitialApproval {
            resources: Arc<Mutex<RegisteredHotkeys>>,
            entered: mpsc::Sender<u64>,
            release: mpsc::Receiver<()>,
            cancel: crikey_platform::HotkeyCancellation,
            refuse: bool,
        }
        impl crikey_platform::HotkeyService for InitialApproval {
            fn register(&mut self, binding: &crikey_platform::HotkeyBinding) -> crikey_core::Result<()> {
                self.entered.send(self.cancel.epoch()).unwrap();
                self.release.recv_timeout(Duration::from_secs(3)).unwrap();
                if self.refuse {
                    Err(crikey_core::CoreError::Invalid(
                        "initial approval declined".into(),
                    ))
                } else {
                    self.resources
                        .lock()
                        .unwrap()
                        .held
                        .insert(binding.accelerator.clone());
                    Ok(())
                }
            }
            fn unregister(&mut self, binding: &crikey_platform::HotkeyBinding) -> crikey_core::Result<()> {
                assert!(self.resources.lock().unwrap().held.remove(&binding.accelerator));
                Ok(())
            }
            fn set_activation_handler(&mut self, handler: Option<crikey_platform::HotkeyActivationHandler>) {
                self.resources.lock().unwrap().handler = handler;
            }
            fn cancellation_handle(&self) -> Option<crikey_platform::HotkeyCancellation> {
                Some(self.cancel.clone())
            }
        }

        for refuse in [false, true] {
            let scratch = Scratch::new("launcher-healthy-startup");
            let directories = hotkey_test_directories(&scratch);
            let config = LauncherConfiguration::load_store(&directories, &[]).unwrap();
            let activation = crikey_app::launcher_settings::configured_hotkey(Some(&config));
            let key = crikey_platform::Accelerator::parse(&activation)
                .unwrap()
                .canonical();
            let mut search = SearchService::new(App::new());
            let mut inputs = HotkeyInputs::new(&search);
            let original_preference_revision = search.command_preferences_snapshot().revision;
            let resources = Arc::new(Mutex::new(RegisteredHotkeys::default()));
            let backend = Arc::clone(&resources);
            let cancel = crikey_platform::HotkeyCancellation::default();
            let cancellation = cancel.clone();
            let (entered, entries) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let (wake, wakes) = mpsc::channel();
            let mut hotkeys = crikey_app::CommandHotkeys::new(
                move || {
                    Ok(Box::new(InitialApproval {
                        resources: backend,
                        entered,
                        release: released,
                        cancel: cancellation,
                        refuse,
                    }))
                },
                move || {
                    let _ = wake.send(());
                },
            );
            // An ordinary early launcher turn cannot race an independent
            // bootstrap approval against the worker's first authoritative load.
            inputs.reconcile(
                &hotkeys,
                &search.command_snapshot(),
                &search.command_preferences_snapshot(),
                activation.clone(),
                None,
            );
            assert!(matches!(entries.try_recv(), Err(mpsc::TryRecvError::Empty)));
            let (preference_wake, preference_wakes) = mpsc::channel();
            let worker = command_preferences::PreferenceWorker::spawn(
                search.command_preferences_store(),
                Some(config),
                directories,
                Vec::new(),
                None,
                (Vec::new(), std::collections::BTreeMap::new()),
                move || {
                    let _ = preference_wake.send(());
                },
            )
            .unwrap();
            preference_wakes.recv_timeout(Duration::from_secs(3)).unwrap();
            let startup = worker.take().unwrap();
            assert_eq!(startup.state, command_preferences::CompletionState::Authoritative);
            let preferences = startup.preferences.unwrap();
            assert_ne!(preferences.revision, original_preference_revision);
            assert!(preferences.preferences.records.is_empty());
            search.publish_command_preferences(preferences);
            inputs.reconcile(
                &hotkeys,
                &search.command_snapshot(),
                &search.command_preferences_snapshot(),
                activation.clone(),
                Some(true),
            );
            let epoch = entries.recv_timeout(Duration::from_secs(3)).unwrap();
            // The first normal authority-backed turn and subsequent unchanged
            // turns share one physical request, including while approval waits.
            inputs.reconcile(
                &hotkeys,
                &search.command_snapshot(),
                &search.command_preferences_snapshot(),
                activation.clone(),
                Some(true),
            );
            assert!(
                !cancel.cancelled(epoch),
                "unchanged startup must not cancel approval"
            );
            release.send(()).unwrap();
            wakes.recv_timeout(Duration::from_secs(3)).unwrap();
            // Do not consume the terminal until another normal unchanged turn:
            // a refusal must not be discarded and silently requested again.
            inputs.reconcile(
                &hotkeys,
                &search.command_snapshot(),
                &search.command_preferences_snapshot(),
                activation,
                Some(true),
            );
            let report = hotkeys
                .take_report()
                .expect("the single approval terminal is retained");
            let status = &report.bindings[&crikey_app::BindingOwner::Launcher];
            assert_eq!(status.problem.is_some(), refuse);
            if refuse {
                assert!(status.active.is_none());
            } else {
                assert_eq!(status.active.as_deref(), Some(key.as_str()));
                emit_registered_hotkey(&resources, &key);
                let receipt = hotkeys.drain_events().pop().unwrap();
                assert_eq!(
                    hotkeys.resolve_event(
                        &receipt,
                        &search.command_snapshot(),
                        &search.command_preferences_snapshot()
                    ),
                    Some(crikey_app::HotkeyDispatch::Launcher)
                );
            }
            assert!(matches!(entries.try_recv(), Err(mpsc::TryRecvError::Empty)));
            assert!(
                !scratch.path.join("config.toml").exists(),
                "no defaults are persisted"
            );
            assert!(hotkeys.shutdown().is_empty());
        }
    }

    #[test]
    fn failed_real_preference_reload_and_late_catalog_keep_only_launcher_revision_independent() {
        use crikey_app::{CatalogBuild, ModernCommandSnapshot, ModernCommandStatus, ModernOwnerCommands};
        use crikey_config::command_preferences::{CommandPreference, CommandPreferences};
        use crikey_core::{
            ArgumentPolicy, CommandAvailability, CommandDeclaration, CommandRef, ExecutableTarget,
        };
        use std::{
            collections::BTreeMap,
            sync::{mpsc, Mutex},
        };

        let scratch = Scratch::new("launcher-failed-reload");
        let directories = hotkey_test_directories(&scratch);
        let mut search = SearchService::new(App::new());
        let reference = search.command_snapshot().commands.keys().next().unwrap().clone();
        let preferences = CommandPreferences {
            records: vec![CommandPreference {
                reference: reference.clone(),
                hidden: false,
                alias: None,
                hotkey: Some("Ctrl+A".into()),
            }],
            ..Default::default()
        };
        let path = scratch.path.join("config.toml");
        std::fs::write(
            &path,
            format!(
                "[commands]\npreferences = '''\n{}'''\n",
                preferences.encode().unwrap()
            ),
        )
        .unwrap();
        let config = LauncherConfiguration::load_store(&directories, &[]).unwrap();
        let activation = crikey_app::launcher_settings::configured_hotkey(Some(&config));
        let key = crikey_platform::Accelerator::parse(&activation)
            .unwrap()
            .canonical();
        let resources = Arc::new(Mutex::new(RegisteredHotkeys::default()));
        let backend = Arc::clone(&resources);
        let (wake, wakes) = mpsc::channel();
        let mut hotkeys = crikey_app::CommandHotkeys::new(
            move || Ok(Box::new(SharedRegisteredHotkeys(backend))),
            move || {
                let _ = wake.send(());
            },
        );
        let mut inputs = HotkeyInputs::new(&search);
        inputs.reconcile(
            &hotkeys,
            &search.command_snapshot(),
            &search.command_preferences_snapshot(),
            activation.clone(),
            None,
        );
        let (preference_wake, preference_wakes) = mpsc::channel();
        let worker = command_preferences::PreferenceWorker::spawn(
            search.command_preferences_store(),
            Some(config),
            directories,
            Vec::new(),
            None,
            (Vec::new(), std::collections::BTreeMap::new()),
            move || {
                let _ = preference_wake.send(());
            },
        )
        .unwrap();
        preference_wakes.recv_timeout(Duration::from_secs(3)).unwrap();
        let startup = worker.take().unwrap();
        assert_eq!(startup.state, command_preferences::CompletionState::Authoritative);
        search.publish_command_preferences(startup.preferences.unwrap());
        let registered_registry = search.command_snapshot();
        inputs.reconcile(
            &hotkeys,
            &registered_registry,
            &search.command_preferences_snapshot(),
            activation.clone(),
            Some(true),
        );
        complete_hotkeys(&hotkeys, &wakes);
        emit_registered_hotkey(&resources, "Ctrl+A");
        let old_command = hotkeys.drain_events().pop().unwrap();
        assert_eq!(
            hotkeys.resolve_event(
                &old_command,
                &search.command_snapshot(),
                &search.command_preferences_snapshot()
            ),
            Some(crikey_app::HotkeyDispatch::Execute {
                reference: reference.clone()
            }),
        );

        std::fs::write(&path, "[invalid").unwrap();
        worker.submit(command_preferences::Request::Poll).unwrap();
        preference_wakes.recv_timeout(Duration::from_secs(3)).unwrap();
        let failed = worker.take().unwrap();
        assert_eq!(failed.state, command_preferences::CompletionState::Unavailable);
        assert!(failed.preferences.is_none() && failed.report.is_some());
        inputs.reconcile(
            &hotkeys,
            &search.command_snapshot(),
            &search.command_preferences_snapshot(),
            activation,
            Some(false),
        );
        // No authoritative preference publication or registration reconciliation
        // follows this completion. A pending owner still finishes real admission.
        let before = search.command_snapshot().revision;
        let owner = PluginId("modern.late-hotkey-catalog".into());
        let item = Item {
            stable_id: ItemId("late".into()),
            plugin_id: owner.clone(),
            category: crikey_core::Category::Command,
            label: "Late".into(),
            description: String::new(),
            target: String::new(),
            search_terms: Vec::new(),
            icon_reference: None,
            argument_policy: ArgumentPolicy::Forbidden,
            hit_policy: crikey_core::HitPolicy::Recorded,
            score_hint: 0,
            metadata: BTreeMap::new(),
            actions: Vec::new(),
        };
        CatalogBuild {
            plugin: owner.clone(),
            instance: 1,
            generation: Generation::ZERO,
            items: vec![item.clone()],
            persist: false,
        }
        .publish(&mut search)
        .unwrap();
        search
            .intake_modern_commands(&ModernCommandSnapshot {
                revision: 1,
                owners: BTreeMap::from([(
                    owner.clone(),
                    Arc::new(ModernOwnerCommands {
                        request_id: 1,
                        instance: 1,
                        generation: Generation::ZERO,
                        incarnation: 1,
                        status: ModernCommandStatus::Ready,
                        declarations: vec![CommandDeclaration {
                            reference: CommandRef {
                                provider_id: owner,
                                command_id: "late".into(),
                            },
                            label: item.label,
                            executable_target: ExecutableTarget::Item {
                                item_id: item.stable_id,
                                action_id: None,
                            },
                            availability: CommandAvailability::Available,
                            argument_policy: ArgumentPolicy::Forbidden,
                        }],
                    }),
                )]),
            })
            .unwrap();
        let registry = search.command_snapshot();
        let preferences = search.command_preferences_snapshot();
        assert_ne!(
            registry.revision, before,
            "the admitted catalog changed executable authority"
        );
        assert!(hotkeys
            .resolve_event(&old_command, &registry, &preferences)
            .is_none());
        emit_registered_hotkey(&resources, "Ctrl+A");
        assert!(hotkeys
            .resolve_event(&hotkeys.drain_events().pop().unwrap(), &registry, &preferences)
            .is_none());
        emit_registered_hotkey(&resources, &key);
        let launcher = hotkeys.drain_events().pop().unwrap();
        assert_eq!(
            hotkeys.resolve_event(&launcher, &registry, &preferences),
            Some(crikey_app::HotkeyDispatch::Launcher)
        );

        // A distinct current preference revision also cannot authorize an old
        // command receipt, even with its original registry revision.
        let mut changed_preferences = (*preferences).clone();
        changed_preferences.revision += 1;
        assert!(hotkeys
            .resolve_event(&old_command, &registered_registry, &changed_preferences)
            .is_none());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "[invalid");
        assert!(hotkeys.shutdown().is_empty());
    }

    fn refused_launcher_binding() -> crikey_app::BindingStatus {
        crikey_app::BindingStatus {
            requested: Some("Ctrl+Alt+Space".into()),
            active: None,
            problem: Some(crikey_app::HotkeyProblem::Unavailable),
        }
    }

    #[cfg(unix)]
    #[test]
    fn real_page_budget_refusal_delivers_one_closed_and_releases_worker_timer() {
        use std::{os::unix::net::UnixDatagram, path::PathBuf};
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let scratch =
            Scratch(std::env::temp_dir().join(format!("crikey-cli-page-budget-{}", std::process::id())));
        std::fs::create_dir_all(scratch.0.join("src")).unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        std::fs::write(
            scratch.0.join("Cargo.toml"),
            format!(
                "[workspace]\n[package]\nname=\"page-budget-worker\"\nversion=\"0.0.0\"\nedition=\"2021\"\n\
             [dependencies]\ncrikey-plugin-sdk={{path={:?}}}\ncrikey-core={{path={:?}}}\n",
                root.join("sdk/rust"),
                root.join("crates/crikey-core"),
            ),
        )
        .unwrap();
        std::fs::write(scratch.0.join("src/main.rs"), r#"
use crikey_core::{Result, PageFrame, PageImage, PageNode, NodeShape, PageInputKind};
use crikey_core::structured_arguments::*;
use crikey_core::structured_view::*;
use crikey_core::result_presentation::{ResultPresentation, ExecutableSchemaBinding, ItemPresentation};
use crikey_plugin_sdk::*;
use std::{os::unix::net::UnixDatagram, sync::Arc};
struct Worker { draws: usize, closes: usize, submits: usize, ordinary: usize }
fn schema() -> Arc<ArgumentSchema> {
    Arc::new(ArgumentSchema { fields: vec![ArgumentField {
        id: FieldId("value".into()), label: "Value".into(), required: true,
        placeholder: None, validation_message: None,
        kind: FieldKind::Text { min_bytes: 1, max_bytes: 128, multiline: false, default: None },
    }] })
}
fn notify(message: &str) {
    UnixDatagram::unbound().unwrap().send_to(message.as_bytes(), "notify").unwrap();
}
impl Plugin for Worker {
    fn start(&mut self, _: &dyn PluginContext) -> Result<()> { Ok(()) }
    fn stop(&mut self, _: &dyn PluginContext) -> Result<()> { Ok(()) }
    fn build_catalog(&mut self, _: &dyn PluginContext, sink: &mut dyn CatalogSink) -> Result<()> {
        sink.emit_batch(vec![
            ItemBuilder::new("typed", "Typed command").build(),
            ItemBuilder::new("launch-grid", "Open grid")
                .action(ActionBuilder::new("open", "Open").build()).build(),
            ItemBuilder::new("launch-detail", "Open detail")
                .action(ActionBuilder::new("open", "Open").build()).build(),
        ])?;
        sink.finish()
    }
    fn supports_structured_views(&self) -> bool { true }
    fn structured_view(&mut self, request: &ViewRequest, context: &dyn PluginContext) -> Result<ViewDescriptor> {
        let target = OwnedItem { owner: context.plugin_id().clone(), item: crikey_core::ItemId("route".into()) };
        let collection = CollectionView {
            items: vec![ItemPresentation { target: target.clone(), section: None, scopes: vec![], image: None }].into(),
            sections: vec![], scopes: vec![], initial_selection: Some(target.clone()), initial_scope: None,
        };
        let mut item = ItemBuilder::new("route", "Retry callback").target("route-only").build();
        item.plugin_id = context.plugin_id().clone();
        Ok(ViewDescriptor {
            title: request.route.0.clone(),
            definitions: vec![RouteItemDefinition {
                item,
                actionless_policy: Some(crikey_core::ExecutionPolicy::Plugin), primary_action: None,
                action_sections: vec![ActionSection { id: "main".into(), label: "Actions".into(), entries: vec![
                    ActionMenuEntry::Action(ExecutablePresentation {
                        action: None, schema: None, shortcut: None, destructive: false,
                    })
                ]}],
            }].into(),
            view: if request.route.0 == "detail" {
                StandardView::Detail(DetailView::prepare(crikey_core::PreviewContent::default(), Some(target))
                    .map_err(|e| crikey_core::CoreError::Invalid(format!("{e:?}")))?)
            } else { StandardView::Grid(GridView { collection, columns: 2 }) },
        })
    }
    fn execute_view(&mut self, _: ViewExecuteRequest, _: &dyn PluginContext) -> Result<ExecuteOutcome> {
        self.ordinary += 1;
        notify(&format!("ordinary:{}", self.ordinary));
        Err(crikey_core::CoreError::Invalid("worker rejected retryable callback".into()))
    }
    fn supports_typed_arguments(&self) -> bool { true }
    fn supports_result_presentation(&self) -> bool { true }
    fn supports_commands(&self) -> bool { true }
    fn commands(&mut self, _: &dyn PluginContext) -> Result<PluginCommands> {
        Ok(PluginCommands::Declarations(vec![CommandBuilder::new("typed", "Typed command", "typed").build()?]))
    }
    fn catalog_presentation(&mut self, context: &dyn PluginContext) -> Result<ResultPresentation> {
        Ok(ResultPresentation { schemas: vec![ExecutableSchemaBinding {
            executable: ExecutableKey { target: OwnedItem {
                owner: context.plugin_id().clone(), item: crikey_core::ItemId("typed".into()),
            }, action: None },
            schema: schema(),
        }], ..Default::default() })
    }
    fn execute_typed(&mut self, request: TypedExecuteRequest, _: &dyn PluginContext)
        -> Result<crikey_core::structured_view::TypedExecutionOutcome> {
        assert!(matches!(request.values.0.get(&FieldId("value".into())),
            Some(StructuredValue::NonSecret(NonSecretValue::Text(value))) if value == "root value"));
        self.submits += 1;
        notify(&format!("typed:{}", self.submits));
        Ok(SubmissionOutcome::Completed.into())
    }
    fn suggest(&mut self, _: Query, _: &dyn PluginContext, sink: &mut dyn SuggestionSink) -> Result<()> {
        notify(&format!("barrier:{}:{}", self.draws, self.closes)); sink.finish()
    }
    fn execute(&mut self, _: ExecuteRequest, _: &dyn PluginContext) -> Result<()> { Ok(()) }
    fn execute_outcome(&mut self, request: ExecuteRequest, _: &dyn PluginContext) -> Result<ExecuteOutcome> {
        let route = match request.item.0.as_str() {
            "launch-grid" => "grid",
            "launch-detail" => "detail",
            _ => return Err(crikey_core::CoreError::Invalid("unknown root navigation target".into())),
        };
        if request.action.as_ref().map(|action| action.0.as_str()) != Some("open") || request.argument.is_some() {
            return Err(crikey_core::CoreError::Invalid("invalid root navigation action".into()));
        }
        let outcome = if route == "grid" {
            StructuredRouteOutcome::Push(RouteId(route.into()))
        } else {
            StructuredRouteOutcome::Replace(RouteId(route.into()))
        };
        Ok(ExecuteOutcome::Navigate(outcome))
    }
    fn page(&mut self, request: PageRequest, _: &dyn PluginContext) -> Result<PageFrame> {
        if request.page_id == "parent" {
            let close = request.events.iter().any(|e| e.kind == PageInputKind::Closed);
            if close { notify("parent-closed"); }
            else if request.events.iter().any(|e| e.kind == PageInputKind::Opened) {
                notify("parent-opened");
            }
            return Ok(PageFrame { generation: request.generation, close, ..Default::default() });
        }
        if request.events.iter().any(|e| e.kind == PageInputKind::Closed) {
            self.closes += 1;
            notify(&format!("closed:{}:{}", self.draws, self.closes));
            return Ok(PageFrame { generation: request.generation, close: true, ..Default::default() });
        }
        self.draws += 1;
        Ok(PageFrame {
            generation: request.generation, redraw_after_ms: 60_000,
            nodes: (1..=3).map(|id| PageNode {
                node_id: id, shape: NodeShape::Image, width: 512.0, height: 512.0,
                image: Some(PageImage {
                    pixel_width: 512, pixel_height: 512, rgba: vec![255; 512*512*4],
                }), ..Default::default()
            }).collect(), ..Default::default()
        })
    }
}
fn main() {
    serve(&mut Worker { draws: 0, closes: 0, submits: 0, ordinary: 0 },
        ServeConfig::from_env("test.page-budget", "0.0.0").unwrap()).unwrap();
}
"#).unwrap();
        let target = root.join("target/native-conformance");
        let output = std::process::Command::new("cargo")
            .args(["build", "--manifest-path"])
            .arg(scratch.0.join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&target)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let package = scratch.0.join("plugins/page-budget");
        std::fs::create_dir_all(&package).unwrap();
        let socket = UnixDatagram::bind(package.join("notify")).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let executable = target.join("debug/page-budget-worker");
        std::fs::write(package.join("crikey.toml"), format!(
            "manifest-version=1\n[plugin]\nid=\"page-budget\"\nname=\"Page budget\"\nversion=\"0.0.0\"\nruntime=\"native\"\nentrypoint={:?}\n",
            executable,
        )).unwrap();
        let mut pipeline = QueryPipeline::new(PipelineConfig::default());
        let mut provider = NativeProvider::load(
            &mut pipeline,
            &[scratch.0.join("plugins")],
            &DisabledPlugins::default(),
        );
        assert_eq!(provider.plugins().len(), 1, "{:?}", provider.unavailable());
        let owner = provider.plugins()[0].clone();
        provider
            .request_catalog_build(&owner, 1, Generation::ZERO)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let catalog = loop {
            if let Some(result) = provider.take_catalog_results().into_iter().next() {
                let crikey_app::CatalogBuildResult::Complete(build) = result else {
                    panic!("worker catalog failed: {result:?}");
                };
                break build;
            }
            assert!(Instant::now() < deadline, "catalog did not complete");
            std::thread::sleep(Duration::from_millis(2));
        };
        let driver = NativeDriver::spawn(provider, pipeline, Box::new(|_| {}));
        let owner = driver.plugins()[0].clone();
        let executor = driver.action_executor();
        let mut router = PluginActionRouter::default();
        router
            .register_with_permissions(driver.permissions(), executor.clone())
            .unwrap();
        let mut search = SearchService::new(App::new());
        search.set_plugin_action_router(Arc::new(router));
        search.replace_catalog(&owner, 1, catalog.items).unwrap();
        search
            .accept_command_catalog(&owner, 1, Generation::ZERO)
            .unwrap();
        search
            .intake_native_commands(&driver.command_snapshot(&owner).unwrap())
            .unwrap();
        for stage in [
            StartupStage::WindowAndHotkey,
            StartupStage::PersistedCatalog,
            StartupStage::AcceptQueries,
        ] {
            search.complete_stage(stage).unwrap();
        }
        let mut model = LauncherViewModel::new();
        model.activate();
        let mut web = web_page_runtime();
        let mut bytes = [0; 128];

        // The same real worker supplies the typed root declaration. Cover an
        // unrelated empty-query standard route through the production shortcut
        // branch, then submit only the exact root binding.
        use crikey_core::structured_view::*;
        let prior_owner = PluginId("prior.owner".into());
        let request = model
            .open_standard_route(
                prior_owner.clone(),
                7,
                StructuredRouteOutcome::Replace(RouteId("prior-grid".into())),
            )
            .unwrap();
        let old_context = ViewExecutionContext {
            route: request.route,
            session: request.session,
            revision: std::num::NonZeroU64::new(1).unwrap(),
        };
        assert!(model.publish_standard_view(
            prior_owner,
            7,
            ViewReply {
                context: old_context.clone(),
                descriptor: Arc::new(ViewDescriptor {
                    title: "Prior grid".into(),
                    definitions: Arc::from([]),
                    view: StandardView::Grid(GridView {
                        columns: 2,
                        collection: CollectionView {
                            items: Arc::from([]),
                            sections: vec![],
                            scopes: vec![],
                            initial_selection: None,
                            initial_scope: None,
                        }
                    }),
                }),
            }
        ));
        let reference = crikey_core::CommandRef {
            provider_id: owner.clone(),
            command_id: "typed".into(),
        };
        let registry_revision = search.command_snapshot().revision;
        let binding = search
            .root_command_binding(&reference, registry_revision)
            .unwrap()
            .unwrap();
        let mut retained = RetainedRows::default();
        assert_eq!(
            open_typed_shortcut_input(
                &mut search,
                &mut model,
                &mut web,
                &mut retained,
                (&reference, registry_revision),
                &binding,
                true,
            ),
            Some("Typed command".into())
        );
        assert_eq!(model.view().unwrap().1, crikey_ui::ViewKind::RootList);
        assert!(model.standard_surface().is_none());
        let application_owner = PluginId(APPLICATION_CATALOG_PLUGIN.into());
        let mut catalog_pipeline = QueryPipeline::new(PipelineConfig::default());
        catalog_pipeline
            .register_plugin(application_owner.clone(), application_provider_policy())
            .unwrap();
        admit_root_query(
            &mut search,
            &mut catalog_pipeline,
            &application_owner,
            &mut model,
            &mut retained,
            "Typed command",
            0,
        )
        .unwrap()
        .1
        .unwrap();
        let input = model.inline_arguments().unwrap();
        assert!(model.accepts_typed_draft(
            input.revision,
            input.draft_revision,
            input.view,
            input.generation
        ));
        assert_eq!(input.executable, binding.executable);
        assert_eq!(
            input.source,
            crikey_app::root_publication_identity(&binding.source)
        );
        assert_eq!(input.fingerprint, binding.schema.fingerprint().unwrap());
        assert!(input.view_context.is_none());
        let values = crikey_core::structured_arguments::ArgumentValues(
            [(
                crikey_core::structured_arguments::FieldId("value".into()),
                crikey_core::structured_arguments::StructuredValue::NonSecret(
                    crikey_core::structured_arguments::NonSecretValue::Text("root value".into()),
                ),
            )]
            .into(),
        );
        let current = search
            .root_inline_binding(model.inline_arguments().unwrap())
            .unwrap();
        let receipt = search.submit_root_typed(&current, values).unwrap();
        let count = socket.recv(&mut bytes).unwrap();
        assert_eq!(&bytes[..count], b"typed:1");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(completion) = executor.poll_plugin_actions().into_iter().next() {
                assert_eq!(completion.request_id, receipt.receipt.request_id);
                assert!(matches!(
                    completion.outcome,
                    Ok(ActionEffect::Typed(
                        crikey_core::structured_arguments::SubmissionOutcome::Completed
                    ))
                ));
                break;
            }
            assert!(Instant::now() < deadline, "root typed callback did not complete");
            std::thread::sleep(Duration::from_millis(2));
        }
        model.apply(crikey_ui::UiCommand::Back);
        let Some(crikey_ui::NavigationRoute::Standard {
            owner,
            producer,
            route,
            ..
        }) = model.take_page_reopen()
        else {
            panic!("Back must reopen the prior grid");
        };
        let fresh = model
            .open_standard_route(owner, producer, StructuredRouteOutcome::Replace(route))
            .unwrap();
        assert_ne!(fresh.session.surface, old_context.session.surface);

        // Genuine route callback failures pass through the same CLI status
        // consumer as the event loop; the live descriptor must permit retry.
        // Catalog provenance is not physical view authority. Obtain each route
        // and its current physical producer from a real root Navigate callback.
        let mut model = LauncherViewModel::new();
        model.activate();
        let mut ordinary = 0;
        for route in ["grid", "detail"] {
            let launch = executor
                .submit_plugin_action_by_id(
                    &reference.provider_id,
                    &ItemId(format!("launch-{route}")),
                    &crikey_core::ActionId("open".into()),
                    None,
                )
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let (producer, outcome) = loop {
                if let Some(completion) = executor.poll_plugin_actions().into_iter().next() {
                    assert_eq!(completion.request_id, launch);
                    let ActionEffect::Navigate { producer, outcome } = completion.outcome.unwrap() else {
                        panic!("root action must grant navigation authority");
                    };
                    break (producer, outcome);
                }
                assert!(
                    Instant::now() < deadline,
                    "root navigation callback did not complete"
                );
                std::thread::sleep(Duration::from_millis(2));
            };
            if route == "grid" {
                assert!(
                    matches!(&outcome, StructuredRouteOutcome::Push(actual) if actual.0 == route),
                    "the actual Grid navigation must retain the root for Back"
                );
            } else {
                assert!(
                    matches!(&outcome, StructuredRouteOutcome::Replace(actual) if actual.0 == route),
                    "the actual Detail navigation must replace Grid, not its root ancestor"
                );
            }
            // Match the production Navigate consumer: retain the one model's
            // monotonically fresh surface identity, then retire only the old
            // route before requesting its replacement from the same producer.
            let previous = model.standard_surface().cloned();
            let previous_session = previous.as_ref().map(|old| old.context.session);
            let request = model
                .open_standard_route(reference.provider_id.clone(), producer, outcome)
                .unwrap();
            let requested_session = request.session;
            if let Some(old) = previous {
                assert_ne!(
                    requested_session, old.context.session,
                    "replacement {route} must use a fresh physical surface"
                );
                search.retire_view(&old.owner, old.context.session);
            }
            web.close("standard route opened");
            search.close_page();
            let id = search
                .request_view(&reference.provider_id, producer, request)
                .unwrap_or_else(|error| panic!(
                    "{route} fresh Open rejected: producer={producer}, session={requested_session:?}, previous={previous_session:?}, error={error:?}"
                ));
            let deadline = Instant::now() + Duration::from_secs(10);
            let reply = loop {
                if let Some(completion) = executor.poll_plugin_actions().into_iter().next() {
                    assert_eq!(completion.request_id, id);
                    let ActionEffect::View(reply) = completion.outcome.unwrap() else {
                        panic!("expected view");
                    };
                    break reply;
                }
                assert!(Instant::now() < deadline, "view callback did not complete");
                std::thread::sleep(Duration::from_millis(2));
            };
            assert!(model.publish_standard_view(reference.provider_id.clone(), producer, reply));
            let original_context = model.standard_surface().unwrap().context.clone();
            let mut visible_frame = model.frame().expect("accepted route publishes its descriptor");
            for _ in 0..2 {
                let Some(UiEffect::ExecuteStandard {
                    owner,
                    context,
                    executable,
                }) = model.apply(crikey_ui::UiCommand::ExecuteDefault)
                else {
                    panic!("route must remain executable");
                };
                let id = search
                    .submit_view_action(&owner, &context, &model.standard_host_state(), &executable, None)
                    .unwrap();
                ordinary += 1;
                let count = socket.recv(&mut bytes).unwrap();
                assert_eq!(&bytes[..count], format!("ordinary:{ordinary}").as_bytes());
                let deadline = Instant::now() + Duration::from_secs(10);
                let error = loop {
                    if let Some(completion) = executor.poll_plugin_actions().into_iter().next() {
                        assert_eq!(completion.request_id, id);
                        break completion.outcome.unwrap_err();
                    }
                    assert!(Instant::now() < deadline, "ordinary callback did not complete");
                    std::thread::sleep(Duration::from_millis(2));
                };
                report_status(
                    &mut model,
                    format!("Action failed ({} / default callback): {error}", owner.0),
                );
                // Native route execution deliberately replaces untrusted SDK
                // exception detail with a host-owned failure. Paint must show
                // that bounded failure, not require the worker's raw message.
                // An identical retry failure may publish no new frame; the
                // renderer correctly keeps the last admitted failure visible.
                if let Some(frame) = model.frame() {
                    visible_frame = frame;
                }
                let prefix = format!("Action failed ({} / default callback): ", owner.0);
                let status = visible_frame
                    .rows
                    .get(visible_frame.selected)
                    .and_then(|row| row.status.as_deref());
                assert!(status.is_some_and(|status|
                    status.starts_with(&prefix)
                        && status.len() > prefix.len()
                        && status.len() <= crikey_ui::action_panel::MAX_ACTION_TEXT_BYTES
                ), "{route} callback rejection must remain visibly bounded; status={status:?}, completion={error:?}");
                assert_eq!(model.standard_surface().unwrap().context, original_context);
                assert!(
                    visible_frame.navigation.unavailable.is_none(),
                    "{route} callback failure must not retire its current route; status={status:?}"
                );
            }
        }

        // Every preceding foreground request has its correlated host terminal.
        // Keep this independent page scenario last: an SDK Closed datagram is
        // emitted before its RPC reply and action-guard release, not after.
        let surface = model.standard_surface().unwrap().clone();
        model.apply(crikey_ui::UiCommand::Back);
        search.retire_view(&surface.owner, surface.context.session);
        assert!(model.standard_surface().is_none());
        assert_eq!(model.view().unwrap().1, crikey_ui::ViewKind::RootList);
        let query = model
            .take_query_refresh()
            .expect("Back must refresh the restored root");
        admit_root_query(
            &mut search,
            &mut catalog_pipeline,
            &application_owner,
            &mut model,
            &mut retained,
            &query,
            0,
        )
        .unwrap()
        .1
        .unwrap();
        // Keep the existing model's monotonic view/session identities; opening
        // pages must not reuse ids remembered by this same physical producer.
        let page_owner = reference.provider_id.clone();
        open_plugin_page(
            &mut search,
            &mut model,
            &mut web,
            &page_owner,
            "parent",
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .unwrap();
        let count = socket.recv(&mut bytes).unwrap();
        assert_eq!(&bytes[..count], b"parent-opened");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(update) = search.poll_page() {
                assert_eq!(
                    admit_page_frame(&mut search, &mut model, &mut web, Arc::new(update.frame)),
                    crikey_ui::PageUpdate::Published
                );
                break;
            }
            assert!(Instant::now() < deadline, "parent page did not publish");
            std::thread::sleep(Duration::from_millis(2));
        }
        open_plugin_page(
            &mut search,
            &mut model,
            &mut web,
            &page_owner,
            "budget",
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .unwrap();
        let count = socket.recv(&mut bytes).unwrap();
        assert_eq!(&bytes[..count], b"parent-closed");
        let deadline = Instant::now() + Duration::from_secs(10);
        let update = loop {
            if let Some(update) = search.poll_page() {
                break update;
            }
            assert!(Instant::now() < deadline, "page did not produce its first frame");
            std::thread::sleep(Duration::from_millis(2));
        };
        assert!(!update.closed);
        update.frame.validate().unwrap();
        assert_eq!(
            admit_page_frame(&mut search, &mut model, &mut web, Arc::new(update.frame)),
            crikey_ui::PageUpdate::ResourceRefused
        );
        assert!(search.page_owner().is_none());
        assert!(model.page().is_none());
        let count = socket.recv(&mut bytes).unwrap();
        assert_eq!(&bytes[..count], b"closed:1:1");
        let Some(crikey_ui::NavigationRoute::CustomPage { plugin, page_id, .. }) = model.take_page_reopen()
        else {
            panic!("quota notice must not strand valid parent");
        };
        assert_eq!(page_id, "parent");
        open_plugin_page(
            &mut search,
            &mut model,
            &mut web,
            &plugin,
            &page_id,
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .unwrap();
        let count = socket.recv(&mut bytes).unwrap();
        assert_eq!(
            &bytes[..count],
            b"parent-opened",
            "B Closed precedes fresh A Opened"
        );
        assert_eq!(model.page().unwrap().page_id, "parent");
        assert!(model
            .frame()
            .unwrap()
            .navigation
            .unavailable
            .unwrap()
            .contains("resource limit"));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(update) = search.poll_page() {
                assert_eq!(
                    admit_page_frame(&mut search, &mut model, &mut web, Arc::new(update.frame)),
                    crikey_ui::PageUpdate::Published
                );
                break;
            }
            assert!(Instant::now() < deadline, "reopened parent page did not publish");
            std::thread::sleep(Duration::from_millis(2));
        }
        driver.submit(Generation::from_raw(1), "barrier", 0, Vec::new(), false, 0);
        let count = socket.recv(&mut bytes).unwrap();
        assert_eq!(
            &bytes[..count],
            b"barrier:1:1",
            "serialized subsequent callback observes one Closed and no redraw after retirement"
        );
        assert!(model
            .frame()
            .unwrap()
            .navigation
            .unavailable
            .unwrap()
            .contains("resource limit"));
        search.close_page();
        let count = socket.recv(&mut bytes).unwrap();
        assert_eq!(&bytes[..count], b"parent-closed");
    }

    #[test]
    fn page_budget_refusal_closes_exact_runtime_but_stale_frame_does_not() {
        let runtime = Arc::new(PageRuntime::default());
        let mut search = page_service(&runtime);
        let mut model = LauncherViewModel::new();
        let mut web = web_page_runtime();
        model.activate();
        open_plugin_page(
            &mut search,
            &mut model,
            &mut web,
            &PluginId("test.page".into()),
            "budget",
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .unwrap();
        let closes = *runtime.closes.lock().unwrap();
        let stale = Arc::new(crikey_core::PageFrame {
            generation: 1,
            ..Default::default()
        });
        assert_eq!(
            admit_page_frame(&mut search, &mut model, &mut web, stale.clone()),
            crikey_ui::PageUpdate::Published
        );
        assert_eq!(
            admit_page_frame(&mut search, &mut model, &mut web, stale),
            crikey_ui::PageUpdate::Ignored
        );
        assert_eq!(*runtime.closes.lock().unwrap(), closes);
        let frame = crikey_core::PageFrame {
            generation: 2,
            nodes: (0..3)
                .map(|id| crikey_core::PageNode {
                    node_id: id + 1,
                    shape: crikey_core::NodeShape::Image,
                    width: 512.0,
                    height: 512.0,
                    image: Some(crikey_core::PageImage {
                        pixel_width: 512,
                        pixel_height: 512,
                        rgba: vec![255; 512 * 512 * 4],
                    }),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        frame.validate().unwrap();
        assert_eq!(
            admit_page_frame(&mut search, &mut model, &mut web, Arc::new(frame)),
            crikey_ui::PageUpdate::ResourceRefused
        );
        assert!(search.page_owner().is_none());
        assert!(model.page().is_none());
        assert_eq!(*runtime.closes.lock().unwrap(), closes + 1);
        assert!(model
            .frame()
            .unwrap()
            .navigation
            .unavailable
            .unwrap()
            .contains("resource limit"));
        assert_eq!(
            admit_page_frame(
                &mut search,
                &mut model,
                &mut web,
                Arc::new(crikey_core::PageFrame::default())
            ),
            crikey_ui::PageUpdate::Ignored
        );
        assert_eq!(*runtime.closes.lock().unwrap(), closes + 1);
    }

    #[test]
    fn initial_shortcut_refusal_after_dismissal_activates_focused_recovery_once() {
        for refusal_on_dismissal_turn in [false, true] {
            assert_initial_shortcut_refusal_recovers(refusal_on_dismissal_turn);
        }
    }

    fn assert_initial_shortcut_refusal_recovers(refusal_on_dismissal_turn: bool) {
        use std::{cell::Cell, sync::mpsc, time::Duration};

        struct RefusingService {
            entered: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }
        impl crikey_platform::HotkeyService for RefusingService {
            fn register(&mut self, _: &crikey_platform::HotkeyBinding) -> crikey_core::Result<()> {
                self.entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(3)).unwrap();
                Err(crikey_core::CoreError::Invalid("approval declined".into()))
            }
            fn unregister(&mut self, _: &crikey_platform::HotkeyBinding) -> crikey_core::Result<()> {
                Ok(())
            }
            fn set_activation_handler(&mut self, _: Option<crikey_platform::HotkeyActivationHandler>) {}
        }

        let runtime = Arc::new(PageRuntime::default());
        let mut search = page_service(&runtime);
        let mut model = LauncherViewModel::new();
        let mut web = web_page_runtime();
        model.set_settings(crikey_app::launcher_settings::rows(None));
        model.activate();
        let (entered, entries) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let (wake, wakes) = mpsc::channel();
        let mut hotkeys = crikey_app::CommandHotkeys::new(
            move || {
                Ok(Box::new(RefusingService {
                    entered,
                    release: released,
                }))
            },
            move || {
                let _ = wake.send(NativeLauncherEvent::ActionCompletion);
            },
        );
        hotkeys.reconcile(
            search.command_snapshot(),
            search.command_preferences_snapshot(),
            Some("Ctrl+Alt+Space".into()),
        );
        entries.recv_timeout(Duration::from_secs(3)).unwrap();
        if !refusal_on_dismissal_turn {
            assert_eq!(
                model.apply(crikey_ui::UiCommand::Dismiss),
                Some(UiEffect::Dismissed)
            );
            web.close("launcher was dismissed");
            search.close_page();
            assert!(model.frame().is_none());
        }
        assert!(hotkeys
            .active_binding(&crikey_app::BindingOwner::Launcher)
            .is_none());
        release.send(()).unwrap();
        assert!(matches!(
            wakes.recv_timeout(Duration::from_secs(3)).unwrap(),
            NativeLauncherEvent::ActionCompletion
        ));
        let report = hotkeys.take_report().unwrap();
        let status = &report.bindings[&crikey_app::BindingOwner::Launcher];
        assert!(status.active.is_none());
        assert!(status.problem.is_some());
        if refusal_on_dismissal_turn {
            // The report was consumed at the start of a CloseRequested turn,
            // before native Dismiss and its Hide disposition run. Recovery
            // must use the settled visibility, not this earlier visible state.
            assert!(model.frame().is_some());
            assert_eq!(
                model.apply(crikey_ui::UiCommand::Dismiss),
                Some(UiEffect::Dismissed)
            );
            web.close("launcher was dismissed");
            search.close_page();
            assert!(model.frame().is_none());
        }

        let activations = Cell::new(0);
        let (activate, activated) = mpsc::channel();
        let mut prepared = false;
        let diagnostic = recover_launcher_hotkey(
            &mut search,
            &mut model,
            &mut web,
            (&crikey_app::BindingOwner::Launcher, status),
            false,
            &mut prepared,
            || {
                activations.set(activations.get() + 1);
                activate.send(NativeLauncherEvent::Activated).unwrap();
                Ok(())
            },
        )
        .unwrap();
        assert!(diagnostic.contains("approval declined"));
        assert!(prepared);
        let recovery_view = model.view();
        assert!(matches!(
            activated.try_recv().unwrap(),
            NativeLauncherEvent::Activated
        ));
        // Consume the same prepared-session branch as native Activated. No
        // manual model activation may supply the side effect under test.
        finish_launcher_activation(&mut search, &mut model, &mut web, &mut prepared);
        assert!(!prepared);
        assert_eq!(model.view(), recovery_view);
        let frame = model.frame().expect("recovery owes a visible frame");
        assert_eq!(
            frame.settings_focus.as_deref(),
            Some(crikey_config::KEY_ACTIVATION_HOTKEY)
        );
        assert!(frame.settings_open);
        let context = crikey_ui::create_launcher_context();
        let paint = crikey_ui::build_launcher_frame(&context, Default::default(), &frame);
        assert!(
            format!("{:?}", paint.output.shapes).contains("Activation hotkey"),
            "the recovery control must actually paint"
        );
        assert!(
            context.memory(|memory| memory.focused()).is_some(),
            "the focused recovery editor must accept keyboard input"
        );

        // Command-only failures and failed replacement with an old launcher
        // binding must not reopen a launcher the user subsequently dismisses.
        model.apply(crikey_ui::UiCommand::Dismiss);
        let unrelated = crikey_app::BindingOwner::Command(crikey_core::CommandRef {
            provider_id: PluginId("test.page".into()),
            command_id: "other".into(),
        });
        let mut replacement = status.clone();
        replacement.active = Some("Ctrl+Space".into());
        for (owner, status) in [
            (&unrelated, status),
            (&crikey_app::BindingOwner::Launcher, &replacement),
        ] {
            assert!(recover_launcher_hotkey(
                &mut search,
                &mut model,
                &mut web,
                (owner, status),
                false,
                &mut prepared,
                || {
                    activations.set(activations.get() + 1);
                    Ok(())
                },
            )
            .is_none());
        }
        assert_eq!(activations.get(), 1);
        assert!(model.frame().is_none());
        assert!(!prepared);
        assert!(hotkeys.shutdown().is_empty());
    }

    #[test]
    fn settings_shortcut_at_navigation_limit_preserves_the_live_page_until_admitted() {
        let runtime = Arc::new(PageRuntime::default());
        let mut search = page_service(&runtime);
        let mut model = LauncherViewModel::new();
        let mut web = web_page_runtime();
        let owner = PluginId("test.page".into());
        let appearance = crikey_ui::appearance::ResolvedAppearance::default();
        model.activate();
        for index in 0..32 {
            let before = model.view();
            open_plugin_page(
                &mut search,
                &mut model,
                &mut web,
                &owner,
                &format!("nested-{index}"),
                (800, 600),
                &appearance,
            )
            .unwrap();
            if model.view() == before {
                break;
            }
        }
        let frame = model.frame().expect("navigation refusal is visible");
        assert!(frame.navigation.unavailable.is_some());
        let view = model.view();
        let page = search.page_owner().expect("the last admitted page is live");
        let closes = *runtime.closes.lock().unwrap();
        let registry = search.command_snapshot();
        let reference = registry
            .commands
            .iter()
            .find(|(_, command)| {
                command.declaration.executable_target
                    == crikey_core::ExecutableTarget::Host(crikey_core::HostCommand::OpenSettings)
            })
            .map(|(reference, _)| reference)
            .unwrap();
        assert!(matches!(
            search.invoke_command(reference, None, registry.revision),
            Ok(crikey_app::CommandSubmission::Host(
                crikey_core::HostCommand::OpenSettings
            ))
        ));
        assert!(!open_shortcut_settings(&mut search, &mut model, &mut web));
        let mut prepared = false;
        assert!(recover_launcher_hotkey(
            &mut search,
            &mut model,
            &mut web,
            (&crikey_app::BindingOwner::Launcher, &refused_launcher_binding()),
            true,
            &mut prepared,
            || panic!("visible recovery must not request another activation"),
        )
        .is_some());
        assert!(!prepared);
        assert_eq!(model.view(), view);
        assert_eq!(search.page_owner(), Some(page.clone()));
        assert_eq!(model.page().unwrap().page_id, page.1);
        assert_eq!(*runtime.closes.lock().unwrap(), closes);
        let input = crikey_core::PageInput {
            kind: crikey_core::PageInputKind::TextInput,
            text: "still live".into(),
            ..Default::default()
        };
        let Some(UiEffect::PageInput(delivered)) =
            model.apply(crikey_ui::UiCommand::PageInput(input.clone()))
        else {
            panic!("the retained page still owns input");
        };
        search.send_page_input(delivered).unwrap();
        assert_eq!(*runtime.inputs.lock().unwrap(), vec![input]);

        assert_eq!(model.apply(crikey_ui::UiCommand::Back), Some(UiEffect::ClosePage));
        web.close("Back");
        search.close_page();
        let crikey_ui::NavigationRoute::CustomPage { plugin, page_id, .. } =
            model.take_page_reopen().unwrap()
        else {
            panic!("Back restores the preceding custom route");
        };
        open_plugin_page(
            &mut search,
            &mut model,
            &mut web,
            &plugin,
            &page_id,
            (800, 600),
            &appearance,
        )
        .unwrap();
        let closes = *runtime.closes.lock().unwrap();
        assert!(recover_launcher_hotkey(
            &mut search,
            &mut model,
            &mut web,
            (&crikey_app::BindingOwner::Launcher, &refused_launcher_binding()),
            true,
            &mut prepared,
            || panic!("visible recovery must not request another activation"),
        )
        .is_some());
        assert!(search.page_owner().is_none());
        assert!(model.page().is_none());
        assert_eq!(*runtime.closes.lock().unwrap(), closes + 1);
        assert!(open_shortcut_settings(&mut search, &mut model, &mut web));
        assert_eq!(*runtime.closes.lock().unwrap(), closes + 1);
    }

    #[test]
    fn settings_back_reopens_a_fresh_page_session_without_replaying_execution() {
        let runtime = Arc::new(PageRuntime::default());
        let mut search = page_service(&runtime);
        let mut model = LauncherViewModel::new();
        let mut web = web_page_runtime();
        let owner = PluginId("test.page".into());
        model.activate();
        open_plugin_page(
            &mut search,
            &mut model,
            &mut web,
            &owner,
            "nested",
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .unwrap();
        let old_view = model.view();
        assert_eq!(
            model.apply(crikey_ui::UiCommand::OpenSettings),
            Some(UiEffect::ClosePage)
        );
        web.close("covered by settings");
        search.close_page();
        assert!(search.page_owner().is_none());
        assert_eq!(*runtime.closes.lock().unwrap(), 1);
        model.apply(crikey_ui::UiCommand::CloseSettings);
        let crikey_ui::NavigationRoute::CustomPage { plugin, page_id, .. } =
            model.take_page_reopen().unwrap()
        else {
            panic!("expected custom route");
        };
        open_plugin_page(
            &mut search,
            &mut model,
            &mut web,
            &plugin,
            &page_id,
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .unwrap();
        assert_ne!(model.view(), old_view);
        assert_eq!(*runtime.opens.lock().unwrap(), 2);
        assert_eq!(search.page_owner(), Some((owner, "nested".into())));
        assert!(model.page().unwrap().web_surface_id.is_none());
        assert!(!model.page().unwrap().answered);
    }

    #[test]
    fn vanished_suspended_page_owner_has_visible_back_instead_of_a_loading_surface() {
        let runtime = Arc::new(PageRuntime::default());
        let mut search = page_service(&runtime);
        let mut model = LauncherViewModel::new();
        let mut web = web_page_runtime();
        model.activate();
        open_plugin_page(
            &mut search,
            &mut model,
            &mut web,
            &PluginId("test.page".into()),
            "nested",
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .unwrap();
        model.apply(crikey_ui::UiCommand::OpenSettings);
        search.close_page();
        model.close_settings();
        let crikey_ui::NavigationRoute::CustomPage { plugin, page_id, .. } =
            model.take_page_reopen().unwrap()
        else {
            panic!("expected custom route");
        };
        let mut unavailable = SearchService::new(App::new());
        assert!(open_plugin_page(
            &mut unavailable,
            &mut model,
            &mut web,
            &plugin,
            &page_id,
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default()
        )
        .is_err());
        let frame = model.frame().unwrap();
        assert!(frame.page.is_none());
        assert!(frame.navigation.unavailable.is_some() && frame.navigation.can_go_back);
        model.apply(crikey_ui::UiCommand::Back);
        assert_eq!(model.view().unwrap().1, crikey_ui::ViewKind::RootList);
    }

    fn page_service(runtime: &Arc<PageRuntime>) -> SearchService {
        page_service_with_permissions(
            runtime,
            crikey_plugin_model::Permissions::legacy_compatibility_baseline(),
        )
    }

    fn page_service_with_permissions(
        runtime: &Arc<PageRuntime>,
        permissions: crikey_plugin_model::Permissions,
    ) -> SearchService {
        let mut router = PluginActionRouter::default();
        router
            .register_with_permissions(
                [(PluginId("test.page".to_owned()), permissions)],
                Arc::clone(runtime) as Arc<dyn crikey_app::PluginActionExecutor>,
            )
            .expect("the stub registers once");
        let mut service = SearchService::new(App::new());
        service.set_plugin_action_router(Arc::new(router));
        service
    }
    fn web_page_runtime() -> WebPageRuntime {
        #[cfg(target_os = "linux")]
        {
            WebPageRuntime::new(std::path::PathBuf::from("/unused"), Arc::new(|| {}), (1, 1))
        }
        #[cfg(not(target_os = "linux"))]
        {
            WebPageRuntime::new()
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn denied_web_declarations_never_construct_a_supervisor() {
        for (permissions, declaration, owner, reason) in [
            (
                Permissions::default(),
                PageWebSurface {
                    url: "https://example.test".to_owned(),
                    storage: WebStorage::Ephemeral,
                },
                PluginId("test.page".to_owned()),
                "network",
            ),
            (
                Permissions {
                    network: true,
                    ..Permissions::default()
                },
                PageWebSurface {
                    url: "https://example.test".to_owned(),
                    storage: WebStorage::Persistent,
                },
                PluginId("test.page".to_owned()),
                "web-storage",
            ),
            (
                Permissions {
                    network: true,
                    web_storage: true,
                    ..Permissions::default()
                },
                PageWebSurface {
                    url: "https://example.test".to_owned(),
                    storage: WebStorage::Persistent,
                },
                PluginId("native.test.page".to_owned()),
                "no registered permissions",
            ),
        ] {
            let plugin_runtime = Arc::new(PageRuntime::default());
            let mut search = page_service_with_permissions(&plugin_runtime, permissions);
            let mut view_model = LauncherViewModel::default();
            let mut web_page = web_page_runtime();
            view_model.activate();
            open_plugin_page(
                &mut search,
                &mut view_model,
                &mut web_page,
                &PluginId("test.page".to_owned()),
                "page",
                (800, 600),
                &crikey_ui::appearance::ResolvedAppearance::default(),
            )
            .expect("page opens");
            assert_eq!(
                view_model.update_page(
                    Arc::new(crikey_core::PageFrame {
                        generation: 1,
                        web: Some(declaration.clone()),
                        ..crikey_core::PageFrame::default()
                    }),
                    false
                ),
                crikey_ui::PageUpdate::Published
            );
            let error = web_page
                .declare(&search, &mut view_model, &owner, &declaration)
                .expect_err("exact owner's manifest refuses the request");
            assert!(error.contains(reason), "{error}");
            assert!(
                web_page.supervisor.is_none(),
                "denial precedes manager construction"
            );
            assert!(web_page.active.is_none(), "no denied surface becomes active");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stay_without_a_document_never_constructs_a_supervisor() {
        let plugin_runtime = Arc::new(PageRuntime::default());
        let mut search = page_service_with_permissions(&plugin_runtime, Permissions::default());
        let mut view_model = LauncherViewModel::default();
        let mut web_page = web_page_runtime();
        view_model.activate();
        open_plugin_page(
            &mut search,
            &mut view_model,
            &mut web_page,
            &PluginId("test.page".to_owned()),
            "page",
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .expect("page opens");
        let declaration = PageWebSurface {
            url: String::new(),
            storage: WebStorage::Ephemeral,
        };
        assert_eq!(
            view_model.update_page(
                Arc::new(crikey_core::PageFrame {
                    generation: 1,
                    web: Some(declaration.clone()),
                    ..crikey_core::PageFrame::default()
                }),
                false
            ),
            crikey_ui::PageUpdate::Published
        );
        let error = web_page
            .declare(
                &search,
                &mut view_model,
                &PluginId("test.page".to_owned()),
                &declaration,
            )
            .expect_err("stay cannot create a document");
        assert!(error.contains("first web-surface declaration"));
        assert!(web_page.supervisor.is_none());
        assert!(web_page.active.is_none());
    }

    /// A late action completion cannot create a surface or a hidden session.
    #[test]
    fn a_page_opening_into_a_dismissed_launcher_is_not_admitted() {
        let runtime = Arc::new(PageRuntime::default());
        let mut search = page_service(&runtime);
        let mut view_model = LauncherViewModel::default();
        let mut web_page = web_page_runtime();
        view_model.dismiss();
        assert!(!view_model.is_visible(), "the launcher starts dismissed");

        open_plugin_page(
            &mut search,
            &mut view_model,
            &mut web_page,
            &PluginId("test.page".to_owned()),
            "page",
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .expect("a dismissed launcher is not a failure");

        assert!(
            search.page_owner().is_none(),
            "no page owns a screen the user cannot see"
        );
        assert!(view_model.page().is_none(), "the model took no surface");
    }

    /// The rollback must not fire on the ordinary path, or no page could ever
    /// open.
    #[test]
    fn a_page_opening_into_a_visible_launcher_survives() {
        let runtime = Arc::new(PageRuntime::default());
        let mut search = page_service(&runtime);
        let mut view_model = LauncherViewModel::default();
        let mut web_page = web_page_runtime();
        view_model.activate();

        open_plugin_page(
            &mut search,
            &mut view_model,
            &mut web_page,
            &PluginId("test.page".to_owned()),
            "page",
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .expect("the page opens");

        assert_eq!(
            *runtime.closes.lock().expect("stub state"),
            0,
            "an accepted page is not closed behind the user's back"
        );
        assert_eq!(
            search.page_owner(),
            Some((PluginId("test.page".to_owned()), "page".to_owned())),
            "the page owns the screen"
        );
        assert!(view_model.page().is_some(), "the model shows the surface");
    }

    #[test]
    fn failed_page_diagnostic_reaches_the_first_refreshed_root_frame() {
        let runtime = Arc::new(PageRuntime::default());
        let mut search = page_service(&runtime);
        for stage in [
            StartupStage::WindowAndHotkey,
            StartupStage::PersistedCatalog,
            StartupStage::AcceptQueries,
        ] {
            search.complete_stage(stage).expect("query startup completes");
        }
        let owner = PluginId(APPLICATION_CATALOG_PLUGIN.to_owned());
        search
            .replace_catalog(&owner, 1, vec![application("Alpha old")])
            .expect("the initial catalog is valid");
        let mut view_model = LauncherViewModel::default();
        let mut web_page = web_page_runtime();
        view_model.activate();
        view_model.apply(crikey_ui::UiCommand::SetQuery("Alpha".to_owned()));
        let old = search.submit_query("Alpha").expect("the initial query succeeds");
        view_model.begin_generation(old);
        view_model.publish(old, search.result_rows(), false);
        open_plugin_page(
            &mut search,
            &mut view_model,
            &mut web_page,
            &PluginId("test.page".to_owned()),
            "page",
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .expect("the page opens");
        let _ = view_model.frame();
        let refreshed_item = application("Alpha fresh");
        let refreshed_id = refreshed_item.stable_id.clone();
        search
            .replace_catalog(&owner, 2, vec![refreshed_item])
            .expect("the catalog changes while the page covers the root");

        let message = close_failed_web_page(
            &mut web_page,
            &mut search,
            &mut view_model,
            "input transport failed".to_owned(),
        );
        assert!(search.page_owner().is_none());
        assert!(view_model.page().is_none());
        assert_eq!(*runtime.closes.lock().expect("runtime state"), 1);

        // Match the callback's refresh drain without consuming a graphical
        // frame between the failure and the fresh synchronous publication.
        let raw = view_model
            .take_query_refresh()
            .expect("closing requests a search");
        assert_eq!(raw, "Alpha");
        let fresh = search.submit_query(&raw).expect("the return query succeeds");
        assert!(fresh > old);
        view_model.begin_generation(fresh);
        view_model.publish(fresh, search.result_rows(), false);
        assert_eq!(view_model.take_query_refresh(), None);
        report_status(&mut view_model, message);

        let frame = view_model.frame().expect("the next graphical frame is ready");
        assert_eq!(frame.generation, fresh);
        assert_eq!(frame.rows.len(), 1);
        assert_eq!(result_identity(&frame.rows[frame.selected]).1, &refreshed_id);
        assert_eq!(
            frame.rows[frame.selected].status.as_deref(),
            Some("Page closed: input transport failed")
        );
    }

    #[test]
    fn reactivation_closes_a_page_even_when_dismissal_was_superseded() {
        let runtime = Arc::new(PageRuntime::default());
        let mut search = page_service(&runtime);
        let mut view_model = LauncherViewModel::default();
        let mut web_page = web_page_runtime();
        let plugin = PluginId("test.page".to_owned());
        view_model.activate();
        open_plugin_page(
            &mut search,
            &mut view_model,
            &mut web_page,
            &plugin,
            "page",
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .expect("the old session opens a page");

        activate_launcher_session(&mut search, &mut view_model, &mut web_page);

        assert!(view_model.is_visible(), "the new launcher session is visible");
        assert!(view_model.page().is_none(), "the new session has no old surface");
        assert!(
            search.page_owner().is_none(),
            "the old plugin no longer owns a page"
        );
        assert_eq!(
            *runtime.closes.lock().expect("runtime state"),
            1,
            "the plugin is told its old page closed even without a dismissal event",
        );

        activate_launcher_session(&mut search, &mut view_model, &mut web_page);
        assert_eq!(
            *runtime.closes.lock().expect("runtime state"),
            1,
            "repeated activation does not close an already retired page twice",
        );

        open_plugin_page(
            &mut search,
            &mut view_model,
            &mut web_page,
            &plugin,
            "replacement",
            (800, 600),
            &crikey_ui::appearance::ResolvedAppearance::default(),
        )
        .expect("the replacement session can open its own page");
        assert_eq!(
            search.page_owner(),
            Some((plugin, "replacement".to_owned())),
            "only the new page owns the replacement session",
        );
        assert_eq!(*runtime.opens.lock().expect("runtime state"), 2);
        assert_eq!(*runtime.closes.lock().expect("runtime state"), 1);
    }

    /// A report of a run that went exactly as asked, for `config()`.
    fn config() -> BenchmarkConfig {
        BenchmarkConfig {
            items: 4,
            queries: 2,
            top_k: 1,
        }
    }

    fn sound_report() -> BenchmarkReport {
        BenchmarkReport {
            format: "test-archive",
            items: 4,
            unique_items: 4,
            build_nanos: 11,
            store_nanos: 22,
            load_nanos: 33,
            query_nanos_p50: 44,
            query_nanos_p95: 55,
            matched_total: 2,
            candidates_examined: 3,
            prefix_samples: 2,
            prefix_latencies: vec![PrefixLatency {
                prefix_chars: 1,
                samples: 2,
                nanos_p50: 41,
                nanos_p95: 51,
                candidates_examined: 3,
            }],
            archive_bytes: 66,
            peak_rss_bytes_after_load: 77,
            peak_rss_bytes_after_query: 88,
            resident_bytes_after_load: 99,
        }
    }

    #[test]
    fn top_level_help_rejects_unknown_extra_arguments() {
        assert_ne!(dispatch(&args(&["help", "--unknown"])), ExitCode::SUCCESS);
        assert_ne!(dispatch(&args(&["version", "--unknown"])), ExitCode::SUCCESS);
        assert_ne!(dispatch(&args(&["--help", "--unknown"])), ExitCode::SUCCESS);
    }

    #[test]
    fn command_help_is_available_without_starting_work() {
        assert_eq!(dispatch(&args(&["run", "--help"])), ExitCode::SUCCESS);
        assert_eq!(dispatch(&args(&["dev", "--help"])), ExitCode::SUCCESS);
        assert_eq!(dispatch(&args(&["package", "--help"])), ExitCode::SUCCESS);
    }

    #[test]
    fn the_benchmark_defaults_to_the_stress_scale_catalog() {
        assert_eq!(
            parse_benchmark_args(&args(&[])),
            Ok(Request::Run(STRESS_CATALOG_SIZE))
        );
    }

    #[test]
    fn the_item_count_is_accepted_in_either_spelling_and_the_last_one_wins() {
        assert_eq!(
            parse_benchmark_args(&args(&["--items", "2048"])),
            Ok(Request::Run(2_048))
        );
        assert_eq!(
            parse_benchmark_args(&args(&["--items=2048"])),
            Ok(Request::Run(2_048))
        );
        assert_eq!(
            parse_benchmark_args(&args(&["--items=1", "--items", "9"])),
            Ok(Request::Run(9))
        );
    }

    #[test]
    fn asking_for_help_measures_nothing() {
        assert_eq!(parse_benchmark_args(&args(&["--help"])), Ok(Request::Usage));
        assert_eq!(parse_benchmark_args(&args(&["-h"])), Ok(Request::Usage));
        // Help wins over an item count that would otherwise be refused: the
        // reply to "how do I use this" is never an error about using it wrong.
        assert_eq!(
            parse_benchmark_args(&args(&["--items=0", "-h"])),
            Ok(Request::Usage)
        );
        assert!(
            parse_benchmark_args(&args(&["--help", "--unknown"])).is_err(),
            "help must not hide an unknown benchmark option"
        );
    }

    #[test]
    fn the_benchmark_refuses_a_workload_it_cannot_run() {
        for rejected in [
            vec!["--items"],
            vec!["--items", "-1"],
            vec!["--items", "two"],
            vec!["--items", "--help"],
            vec!["--items", "0"],
            vec!["--items=0"],
            vec!["--queries", "8"],
            vec!["500000"],
            vec![""],
        ] {
            assert!(
                parse_benchmark_args(&args(&rejected)).is_err(),
                "`{rejected:?}` is not a workload this command can honour"
            );
        }
    }

    #[test]
    fn the_usage_documents_the_default_the_parser_actually_applies() {
        let usage = benchmark_usage();
        assert!(
            usage.contains(&STRESS_CATALOG_SIZE.to_string()),
            "the documented default must be the one `--items` falls back to: {usage}"
        );
    }

    #[test]
    fn every_reported_field_is_printed_as_one_key_equals_value_line() {
        let rendered = report_lines(&config(), &sound_report());

        assert_eq!(
            rendered,
            "format=test-archive\n\
             config_items=4\n\
             config_queries=2\n\
             config_top_k=1\n\
             items=4\n\
             unique_items=4\n\
             build_nanos=11\n\
             store_nanos=22\n\
             load_nanos=33\n\
             query_nanos_p50=44\n\
             query_nanos_p95=55\n\
             matched_total=2\n\
             candidates_examined=3\n\
             prefix_samples=2\n\
             archive_bytes=66\n\
             peak_rss_bytes_after_load=77\n\
             peak_rss_bytes_after_query=88\n\
             resident_bytes_after_load=99\n\
             prefix_1_samples=2\n\
             prefix_1_nanos_p50=41\n\
             prefix_1_nanos_p95=51\n\
             prefix_1_candidates_examined=3\n"
        );
    }

    #[test]
    fn the_printed_report_is_splittable_without_quoting_rules() {
        let rendered = report_lines(&config(), &sound_report());

        let mut keys = Vec::new();
        for line in rendered.lines() {
            let (key, value) = line.split_once('=').expect("every line is one key=value pair");
            assert!(!key.is_empty(), "`{line}` carries no key");
            assert!(!value.is_empty(), "`{line}` carries no value");
            assert!(!value.contains('='), "`{line}` splits ambiguously");
            keys.push(key);
        }

        let unique: std::collections::HashSet<_> = keys.iter().collect();
        assert_eq!(
            unique.len(),
            keys.len(),
            "a repeated key would shadow a field: {keys:?}"
        );
    }

    #[test]
    fn a_sound_round_trip_is_not_a_failure() {
        assert_eq!(measurement_failure(&config(), &sound_report()), None);
    }

    #[test]
    fn a_report_that_describes_another_workload_is_a_failure() {
        // The harness answers an unwritable cache with an empty reload rather
        // than a panic. The figures are real; they are not a measurement of the
        // catalog that was asked for, and the exit status has to say so.
        let empty = BenchmarkReport {
            items: 0,
            unique_items: 0,
            matched_total: 0,
            ..sound_report()
        };
        assert!(measurement_failure(&config(), &empty).is_some());

        let lossy = BenchmarkReport {
            unique_items: 3,
            ..sound_report()
        };
        assert!(measurement_failure(&config(), &lossy).is_some());

        let unsearchable = BenchmarkReport {
            matched_total: 0,
            ..sound_report()
        };
        assert!(measurement_failure(&config(), &unsearchable).is_some());
    }

    #[test]
    fn built_in_application_results_cross_intake_before_prompt_publication() {
        use std::collections::BTreeMap;

        use crikey_core::{ArgumentPolicy, Category, HitPolicy, ItemId};
        use crikey_input_scheduler::{BatchCompletion, QueryTraceEvent};

        let owner = PluginId(APPLICATION_CATALOG_PLUGIN.to_owned());
        let application = |id: &str, label: &str, score_hint: i32| Item {
            stable_id: ItemId(id.to_owned()),
            plugin_id: owner.clone(),
            category: Category::Application,
            label: label.to_owned(),
            description: format!("launch {label}"),
            target: format!("app://{id}"),
            search_terms: Vec::new(),
            icon_reference: None,
            argument_policy: ArgumentPolicy::Forbidden,
            hit_policy: HitPolicy::Recorded,
            score_hint,
            metadata: BTreeMap::new(),
            actions: Vec::new(),
        };

        let mut search = SearchService::new(App::new());
        search
            .complete_stage(StartupStage::WindowAndHotkey)
            .expect("window startup completes");
        search
            .replace_catalog(
                &owner,
                1,
                vec![
                    application("firefox", "Firefox Browser", 30),
                    application("campfire", "Campfire Notes", 20),
                    application("water", "Water Clock", 10),
                ],
            )
            .expect("the application catalog is valid");
        search
            .complete_stage(StartupStage::PersistedCatalog)
            .expect("catalog startup completes");
        search
            .complete_stage(StartupStage::AcceptQueries)
            .expect("query startup completes");

        let search_generation = search.submit_query("fire").expect("the local query is immediate");
        let search_rows = search.result_rows();
        assert_eq!(search_rows.len(), 2);
        assert!(
            search_rows.iter().all(|row| !row.highlights.is_empty()),
            "the renderer must receive SearchService match evidence"
        );
        let expected_ids = search_rows
            .iter()
            .map(|row| result_identity(row).1.clone())
            .collect::<Vec<_>>();
        let expected_highlights = search_rows
            .iter()
            .map(|row| row.highlights.clone())
            .collect::<Vec<_>>();
        let result_items = search
            .results()
            .iter()
            .map(|hit| hit.item.clone())
            .collect::<Vec<_>>();

        let mut pipeline = QueryPipeline::new(PipelineConfig::default());
        pipeline
            .register_plugin(owner.clone(), application_provider_policy())
            .expect("the built-in provider registers once");
        let mut view_model = LauncherViewModel::new();
        view_model.activate();
        // The launcher only reaches `begin_generation` from the query effect,
        // so by then the view model already holds the text. Publishing under an
        // empty query presents nothing at all — that is the empty-query rule,
        // not the intake path this test is about.
        assert_eq!(
            view_model.apply(crikey_ui::UiCommand::SetQuery("fire".to_owned())),
            Some(UiEffect::Query("fire".to_owned()))
        );
        view_model.begin_generation(search_generation);

        let frame = drive_application_provider(&mut pipeline, &owner, "fire", result_items, 17)
            .expect("the admitted current batch produces a frame");
        assert_eq!(frame.generation, search_generation);
        if frame.generation == search_generation {
            view_model.publish(search_generation, search_rows, frame.pending_plugins);
        }
        let published = view_model
            .frame()
            .expect("the successful current frame unlocks UI publication");

        let pipeline_ids = frame
            .rows
            .iter()
            .map(|row| result_identity(row).1.clone())
            .collect::<Vec<_>>();
        let published_ids = published
            .rows
            .iter()
            .map(|row| result_identity(row).1.clone())
            .collect::<Vec<_>>();
        let published_highlights = published
            .rows
            .iter()
            .map(|row| row.highlights.clone())
            .collect::<Vec<_>>();
        assert_eq!(pipeline_ids, expected_ids);
        assert_eq!(published_ids, expected_ids);
        assert_eq!(published_highlights, expected_highlights);

        let diagnostics = pipeline.diagnostics();
        assert_eq!(diagnostics.dispatched_requests, 1);
        assert_eq!(diagnostics.in_flight_requests, 0);
        assert_eq!(diagnostics.rejected_stale_results, 0);
        assert_eq!(pipeline.intake_diagnostics().admitted(), 1);
        assert_eq!(pipeline.intake_diagnostics().merged(), 1);
        assert_eq!(pipeline.intake_depth().batches, 0);
        assert_eq!(
            pipeline.next_wakeup(),
            None,
            "local search must not wait on debounce"
        );
        assert!(pipeline.trace().iter().any(|event| {
            matches!(
                event,
                QueryTraceEvent::Keystroke {
                    at: 17,
                    generation: observed,
                    ..
                } if *observed == search_generation
            )
        }));
        assert!(pipeline.trace().iter().any(|event| {
            matches!(
                event,
                QueryTraceEvent::Dispatched {
                    at: 17,
                    plugin,
                    generation: observed,
                } if plugin == &owner && *observed == search_generation
            )
        }));
        assert!(pipeline.trace().iter().any(|event| {
            matches!(
                event,
                QueryTraceEvent::ResultBatch {
                    at: 17,
                    plugin,
                    generation: observed,
                    items: 2,
                    completion: BatchCompletion::Final,
                } if plugin == &owner && *observed == search_generation
            )
        }));
        assert!(pipeline.trace().iter().any(|event| {
            matches!(
                event,
                QueryTraceEvent::FinalResult {
                    at: 17,
                    plugin,
                    generation: observed,
                    ..
                } if plugin == &owner && *observed == search_generation
            )
        }));
        assert!(pipeline.trace().iter().any(|event| {
            matches!(
                event,
                QueryTraceEvent::Presentation {
                    at: 17,
                    generation: observed,
                    visible_items: 2,
                } if *observed == search_generation
            )
        }));
        assert!(
            !pipeline
                .trace()
                .iter()
                .any(|event| matches!(event, QueryTraceEvent::StaleResultRejected { .. })),
            "the UI boundary must never receive a stale built-in batch"
        );
    }

    /// A common letter matches more applications than one batch may carry, and
    /// the launcher must still say it has finished.
    ///
    /// The built-in provider hands `SearchService`'s hits to the pipeline as a
    /// single `ResultBatch`. Selection admits up to
    /// `max_items_per_plugin_per_query` (250 by default) but the aggregator
    /// refuses any batch over `max_items_per_batch` (50), so on a machine with a
    /// real Start Menu, typing one common letter produced a batch that was
    /// rejected outright: no rows, and — because the refused batch leaves the
    /// request unsettled — `pending_plugins` stayed true, so the launcher sat
    /// there saying "Providers are still responding" with no plugins installed
    /// at all. Rarer letters matched fewer than fifty and worked, which is what
    /// made it look like a slow search rather than a broken one.
    #[test]
    fn a_query_matching_more_applications_than_one_batch_holds_still_settles() {
        use std::collections::BTreeMap;

        use crikey_core::{ArgumentPolicy, Category, HitPolicy, ItemId};

        let owner = PluginId(APPLICATION_CATALOG_PLUGIN.to_owned());
        let application = |id: &str, label: &str| Item {
            stable_id: ItemId(id.to_owned()),
            plugin_id: owner.clone(),
            category: Category::Application,
            label: label.to_owned(),
            description: format!("launch {label}"),
            target: format!("app://{id}"),
            search_terms: Vec::new(),
            icon_reference: None,
            argument_policy: ArgumentPolicy::Forbidden,
            hit_policy: HitPolicy::Recorded,
            score_hint: 0,
            metadata: BTreeMap::new(),
            actions: Vec::new(),
        };

        // Comfortably over the fifty-item batch ceiling, which a Start Menu
        // clears on any common letter.
        let catalog: Vec<Item> = (0..120)
            .map(|index| application(&format!("app-{index}"), &format!("Alpha Application {index}")))
            .collect();

        let mut search = SearchService::new(App::new());
        search
            .complete_stage(StartupStage::WindowAndHotkey)
            .expect("window startup completes");
        search
            .replace_catalog(&owner, 1, catalog)
            .expect("the application catalog is valid");
        search
            .complete_stage(StartupStage::PersistedCatalog)
            .expect("catalog startup completes");
        search
            .complete_stage(StartupStage::AcceptQueries)
            .expect("query startup completes");

        search.submit_query("a").expect("the local query is immediate");
        let matched = search.results().len();
        assert!(
            matched > 50,
            "the fixture must exceed one batch to exercise the ceiling, matched {matched}"
        );
        let result_items = search
            .results()
            .iter()
            .map(|hit| hit.item.clone())
            .collect::<Vec<_>>();

        let mut pipeline = QueryPipeline::new(PipelineConfig::default());
        pipeline
            .register_plugin(owner.clone(), application_provider_policy())
            .expect("the built-in provider registers once");

        let frame = drive_application_provider(&mut pipeline, &owner, "a", result_items, 17)
            .expect("the built-in provider presents a frame");
        assert!(
            !frame.pending_plugins,
            "the built-in catalog is synchronous and has answered, so nothing is \
             outstanding: a frame that still claims to be waiting leaves the \
             launcher spinning until the next keystroke"
        );
        assert!(
            !frame.rows.is_empty(),
            "a query matching {matched} applications must show some of them"
        );
    }

    #[test]
    fn cli_catalog_composition_preserves_foreign_owned_matches() {
        use crikey_core::{ArgumentPolicy, Category, HitPolicy, ItemId};
        use std::collections::BTreeMap;

        let owner = PluginId(APPLICATION_CATALOG_PLUGIN.to_owned());
        let native = PluginId("native.preview-demo".to_owned());
        let modern = PluginId("modern.catalog-demo".to_owned());
        let item = |plugin: &PluginId, id: &str| Item {
            stable_id: ItemId(id.to_owned()),
            plugin_id: plugin.clone(),
            category: Category::Application,
            label: format!("Preview {id}"),
            description: String::new(),
            target: format!("plugin://{id}"),
            search_terms: Vec::new(),
            icon_reference: None,
            argument_policy: ArgumentPolicy::Forbidden,
            hit_policy: HitPolicy::Recorded,
            score_hint: 0,
            metadata: BTreeMap::new(),
            actions: Vec::new(),
        };
        // Exercise both an empty builtin answer and a mixed-owner answer.
        for include_builtin in [false, true] {
            let mut search = SearchService::new(App::new());
            search.complete_stage(StartupStage::WindowAndHotkey).unwrap();
            search
                .replace_catalog(&native, 1, vec![item(&native, "native")])
                .unwrap();
            search
                .replace_catalog(&modern, 1, vec![item(&modern, "modern")])
                .unwrap();
            if include_builtin {
                search
                    .replace_catalog(&owner, 1, vec![item(&owner, "builtin")])
                    .unwrap();
            }
            search.complete_stage(StartupStage::PersistedCatalog).unwrap();
            search.complete_stage(StartupStage::AcceptQueries).unwrap();
            let generation = search.submit_query("preview").unwrap();
            let expected = search.result_rows();
            assert_eq!(expected.len(), if include_builtin { 3 } else { 2 });
            let mut pipeline = QueryPipeline::new(PipelineConfig::default());
            pipeline
                .register_plugin(owner.clone(), application_provider_policy())
                .unwrap();
            let mut retained = RetainedRows::default();
            // The same synchronous composition edge used by UiEffect::Query.
            prepare_catalog_rows(
                &search,
                &mut pipeline,
                &owner,
                "preview",
                generation,
                17,
                &mut retained,
            )
            .expect("foreign catalog owners must not poison builtin intake");
            let mut view_model = LauncherViewModel::new();
            view_model.activate();
            view_model.apply(crikey_ui::UiCommand::SetQuery("preview".to_owned()));
            view_model.begin_generation(generation);
            publish_projected_rows(&search, &retained, &mut view_model, generation);
            let frame = view_model.frame().unwrap();
            assert_eq!(
                frame
                    .rows
                    .iter()
                    .map(|row| (&row.target, &row.highlights))
                    .collect::<Vec<_>>(),
                expected
                    .iter()
                    .map(|row| (&row.target, &row.highlights))
                    .collect::<Vec<_>>(),
            );
            assert!(frame.rows.iter().any(|row| result_identity(row).0 == &native));
            assert!(frame.rows.iter().any(|row| result_identity(row).0 == &modern));
            assert!(!retained.pending());
            assert_eq!(pipeline.diagnostics().in_flight_requests, 0);
            assert_eq!(pipeline.intake_depth().batches, 0);
            assert!(pipeline.take_errors().is_empty());
            assert!(search.results().iter().any(|hit| hit.item.plugin_id == native));
        }
    }

    #[test]
    fn rejected_synchronous_intake_reports_error_and_retires_request() {
        use crikey_core::{ArgumentPolicy, Category, HitPolicy, ItemId};
        let owner = PluginId(APPLICATION_CATALOG_PLUGIN.to_owned());
        let foreign = Item {
            stable_id: ItemId("foreign".to_owned()),
            plugin_id: PluginId("native.foreign".to_owned()),
            category: Category::Application,
            label: "Foreign".to_owned(),
            description: String::new(),
            target: String::new(),
            search_terms: Vec::new(),
            icon_reference: None,
            argument_policy: ArgumentPolicy::Forbidden,
            hit_policy: HitPolicy::Recorded,
            score_hint: 0,
            metadata: Default::default(),
            actions: Vec::new(),
        };
        let mut pipeline = QueryPipeline::new(PipelineConfig::default());
        pipeline
            .register_plugin(owner.clone(), application_provider_policy())
            .unwrap();
        let error = drive_application_provider(&mut pipeline, &owner, "foreign", vec![foreign], 17)
            .expect_err("a rejected batch is not a successful empty answer");
        assert!(error.contains("OwnerMismatch"), "{error}");
        assert_eq!(pipeline.diagnostics().in_flight_requests, 0);
        assert_eq!(pipeline.intake_depth().batches, 0);
        let next = drive_application_provider(&mut pipeline, &owner, "next", Vec::new(), 18)
            .expect("a rejected generation must not strand the next query");
        assert!(!next.pending_plugins);
    }

    fn row(plugin: &str, label: &str) -> crikey_ui::ResultRow {
        crikey_ui::ResultRow {
            target: crikey_ui::ActionTarget::Result {
                owner: PluginId(plugin.to_owned()),
                item: ItemId(label.to_owned()),
            },
            source: Some(crikey_ui::ResultSource {
                owner: PluginId(plugin.to_owned()),
                item: ItemId(label.to_owned()),
                kind: crikey_ui::ResultSourceKind::Ordinary,
            }),
            command_state: None,
            label: label.to_owned(),
            description: String::new(),
            icon_reference: None,
            icon: None,
            category: String::new(),
            plugin_name: plugin.to_owned(),
            highlights: Vec::new(),
            argument_hint: None,
            status: None,
            default_action: None,
            alternate_actions: Vec::new(),
            deferred_preview: None,
        }
    }

    fn result_identity(row: &crikey_ui::ResultRow) -> (&PluginId, &ItemId) {
        match &row.target {
            crikey_ui::ActionTarget::Result { owner, item } => (owner, item),
            crikey_ui::ActionTarget::Command(_) => panic!("expected ordinary result identity"),
        }
    }

    #[test]
    fn native_driver_outcomes_merge_catalog_once_and_prefer_live_suggestions() {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::thread;

        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        fn wait_for<T>(stage: &str, mut observe: impl FnMut() -> Option<T>) -> T {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if let Some(value) = observe() {
                    return value;
                }
                assert!(
                    Instant::now() < deadline,
                    "native CLI composition timed out: {stage}"
                );
                thread::sleep(Duration::from_millis(2));
            }
        }
        // Reuse the real SDK worker, including its empty catalog-only suggestion
        // stream. Build separately, as the existing native preview consumers do.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let target = root.join("target/cli-catalog-conformance");
        let output = std::process::Command::new("cargo")
            .current_dir(&root)
            .args([
                "build",
                "-p",
                "crikey-plugin-sdk",
                "--example",
                "preview",
                "--target-dir",
            ])
            .arg(&target)
            .output()
            .expect("build real SDK preview worker");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let executable = target
            .join("debug/examples")
            .join(if cfg!(windows) { "preview.exe" } else { "preview" })
            .canonicalize()
            .unwrap();
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "crikey-cli-catalog-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        )));
        let package = scratch.0.join("preview-demo");
        std::fs::create_dir_all(&package).unwrap();
        let executable = executable
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        std::fs::write(package.join("crikey.toml"), format!(
            "manifest-version = 1\n[plugin]\nid = \"preview-demo\"\nname = \"Friendly display label\"\nversion = \"0.1.0\"\nruntime = \"native\"\nentrypoint = \"{executable}\"\n",
        )).unwrap();
        let plugin = PluginId("native.preview-demo".to_owned());
        let mut provider_pipeline = QueryPipeline::new(PipelineConfig::default());
        let mut provider = NativeProvider::load_with_collection_window(
            &mut provider_pipeline,
            &[scratch.0.clone()],
            Duration::from_secs(10),
            &DisabledPlugins::default(),
        );
        assert_eq!(
            provider.plugins(),
            &[plugin.clone()],
            "{:?}",
            provider.unavailable()
        );
        provider
            .request_catalog_build(&plugin, 1, Generation::ZERO)
            .unwrap();
        let build = wait_for("catalog", || provider.take_catalog_results().into_iter().next());
        let crikey_app::CatalogBuildResult::Complete(build) = build else {
            panic!("real catalog must complete");
        };
        let mut catalog = build.items;
        // Distinguish stale catalog payloads from live suggestions with identical
        // identities, while making the worker's empty-query mode host-searchable.
        for item in &mut catalog {
            item.description = "Catalog payload".to_owned();
            item.search_terms.push("catalog-only".to_owned());
        }
        let mut catalog_only = catalog[0].clone();
        catalog_only.stable_id = crikey_core::ItemId("catalog-retained".to_owned());
        catalog_only.label = "Preview catalog retained".to_owned();
        catalog.push(catalog_only);
        let mut search = SearchService::new(App::new());
        search.complete_stage(StartupStage::WindowAndHotkey).unwrap();
        search.replace_catalog(&plugin, 1, catalog).unwrap();
        search.complete_stage(StartupStage::PersistedCatalog).unwrap();
        search.complete_stage(StartupStage::AcceptQueries).unwrap();
        let owner = PluginId(APPLICATION_CATALOG_PLUGIN.to_owned());
        let mut pipeline = QueryPipeline::new(PipelineConfig::default());
        pipeline
            .register_plugin(owner.clone(), application_provider_policy())
            .unwrap();
        let (wake, awakened) = std::sync::mpsc::channel();
        let driver = NativeDriver::spawn(
            provider,
            provider_pipeline,
            Box::new(move |_| {
                let _ = wake.send(());
            }),
        );
        let mut retained = RetainedRows::default();
        for (now, query) in [(17, "catalog-only"), (18, "preview")] {
            let generation = search.submit_query(query).unwrap();
            prepare_catalog_rows(
                &search,
                &mut pipeline,
                &owner,
                query,
                generation,
                now,
                &mut retained,
            )
            .unwrap();
            assert_eq!(
                retained.project_rows(&search, None).0.len(),
                8,
                "catalog rows publish before worker completion"
            );
            retained.mark_pending(generation, RowSource::Native, true);
            driver.submit(generation, query, now, Vec::new(), false, 0);
            let outcome = wait_for("suggestions", || {
                let outcome = driver.take_outcome()?;
                (outcome.generation == generation && !outcome.pending_plugins).then_some(outcome)
            });
            assert!(awakened.recv_timeout(Duration::from_secs(2)).is_ok());
            let expected_suggestions = outcome.rows.clone();
            retained.absorb(
                generation,
                RowSource::Native,
                &outcome.rows,
                outcome.pending_plugins,
            );
            let merged = retained.project_rows(&search, None).0;
            assert_eq!(
                merged.len(),
                8,
                "catalog and suggestions must never duplicate an identity"
            );
            assert!(!retained.pending());
            if query == "catalog-only" {
                assert!(expected_suggestions.is_empty());
                assert!(merged.iter().all(|row| row.description == "Catalog payload"));
            } else {
                assert_eq!(expected_suggestions.len(), 7);
                assert_eq!(result_identity(&merged[0]).1 .0, "catalog-retained");
                assert_eq!(
                    merged[1..]
                        .iter()
                        .map(|row| (&row.target, &row.description))
                        .collect::<Vec<_>>(),
                    expected_suggestions
                        .iter()
                        .map(|row| (&row.target, &row.description))
                        .collect::<Vec<_>>(),
                    "actual suggestion payloads and publication order win over catalog copies",
                );
                assert!(merged[1..].iter().all(|row| row.description != "Catalog payload"));
            }
            assert!(merged.iter().all(|row| result_identity(row).0 == &plugin));
            retained.absorb(Generation::ZERO, RowSource::Native, &[], false);
            assert_eq!(
                retained.project_rows(&search, None).0.len(),
                8,
                "stale completion cannot restore old rows"
            );
        }
    }

    #[test]
    fn retained_rows_merge_ranked_legacy_and_modern_by_source() {
        let search = SearchService::new(App::new());
        let generation = Generation::from_raw(7);
        let mut retained = RetainedRows::default();

        // The synchronous publish, with every async source still out.
        retained.set_builtin(generation, vec![row("builtin.app", "app")]);
        retained.mark_pending(generation, RowSource::Builtin, false);
        retained.mark_pending(generation, RowSource::Files, true);
        retained.mark_pending(generation, RowSource::Legacy, true);
        retained.mark_pending(generation, RowSource::Modern, true);
        assert!(retained.pending(), "outstanding providers keep the frame pending");

        // The legacy supervisor answers with only its own suggestions.
        retained.absorb(
            generation,
            RowSource::Legacy,
            &[row("legacy.files", "file")],
            false,
        );
        // Then the file provider, whose items were ranked into the answer, so
        // its row arrives as part of the ranked group and not beside it.
        retained.set_builtin(
            generation,
            vec![row(FILE_SEARCH_PLUGIN, "report.txt"), row("builtin.app", "app")],
        );
        retained.mark_pending(generation, RowSource::Files, false);
        // The modern supervisor also returns only its own suggestions. Its
        // outcome must not replace the host's newer ranked file answer.
        retained.absorb(generation, RowSource::Modern, &[row("modern.web", "web")], false);

        let sources: Vec<String> = retained
            .project_rows(&search, None)
            .0
            .iter()
            .map(|r| r.plugin_name.clone())
            .collect();
        // Kills two mutations at once: "each supervisor's publish clobbers the
        // other" would leave only the ranked group + `modern.web`, and
        // "rebuild the ranked group from the provider's frame" would lose the
        // file row.
        assert_eq!(
            sources,
            vec![FILE_SEARCH_PLUGIN, "builtin.app", "legacy.files", "modern.web"],
            "the ranked group keeps its own order, and legacy and modern rows follow it",
        );
        assert!(
            !retained.pending(),
            "once every source has answered the merged frame is no longer pending",
        );
    }

    /// A file backend that takes the query and does not answer, the way a hung
    /// mount or an index socket that never replies does. `FILE_SEARCH_DEADLINE`
    /// is a promise the backend is asked to keep, not one the launcher can
    /// enforce.
    ///
    /// It returns on cancellation only so that dropping the driver at the end of
    /// the test can join the worker thread; the call is still outstanding for
    /// the whole of the test proper.
    struct WedgedFileSearch {
        entered: std::sync::mpsc::Sender<()>,
    }

    impl crikey_app::FileItemSearch for WedgedFileSearch {
        fn search_file_items(
            &self,
            _plugin: &PluginId,
            query: &crikey_platform::FileSearchQuery,
        ) -> Option<crikey_core::Result<(Vec<Item>, crikey_platform::FileSearchResults)>> {
            let _ = self.entered.send(());
            while !query.cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            None
        }
    }

    /// The readiness invariant, end to end: a source that marks itself pending
    /// settles that generation.
    ///
    /// The file source is the only one whose pending mark nothing else can
    /// clear — no later query for the same generation, no sibling provider — so
    /// a generation it takes on and never answers leaves the launcher saying
    /// "Providers are still responding" for the rest of the session.
    #[test]
    fn a_file_source_marked_pending_settles_even_when_its_backend_never_answers() {
        let generation = Generation::from_raw(9);
        let owner = PluginId(FILE_SEARCH_PLUGIN.to_owned());
        let (entered, entries) = std::sync::mpsc::channel();
        let search = WedgedFileSearch { entered };
        let mut pipeline = crikey_app::QueryPipeline::new(crikey_app::PipelineConfig::default());
        pipeline
            .register_plugin(owner.clone(), file_provider::file_provider_policy())
            .expect("the file provider registers once");
        let driver = file_provider::FileSearchDriver::spawn(
            owner.clone(),
            pipeline,
            Box::new(move || Box::new(search)),
            || {},
        );

        // Exactly the query arm's order: hand the query over, then mark the
        // source pending on the driver's own answer to whether it took it.
        let mut search_service = ranked_service(&[]);
        let mut retained = RetainedRows::default();
        let files_outstanding = driver.submit(generation, "quarterly", 1_000);
        retained.set_builtin(generation, vec![row("builtin.app", "app")]);
        retained.mark_pending(generation, RowSource::Files, files_outstanding);
        assert!(
            files_outstanding && retained.pending(),
            "the frame is pending while the file source owes an answer, or this test proves nothing"
        );
        // Provably inside the backend: the worker is stuck, not merely slow to
        // start.
        entries.recv().expect("the worker reaches the backend");

        // A later turn of the event loop, a minute on — long past any deadline
        // the driver could still be waiting on.
        if let Some(outcome) = driver.take_outcome(61_000) {
            absorb_file_items(&mut search_service, &mut retained, &owner, outcome);
        }

        assert!(
            !retained.pending(),
            "a generation the file source took on must settle, even with no answer from the backend"
        );
        let sources: Vec<String> = retained
            .project_rows(&search_service, None)
            .0
            .iter()
            .map(|r| r.plugin_name.clone())
            .collect();
        assert_eq!(
            sources,
            ["builtin.app"],
            "settling contributes no file rows and removes none of the ranked group"
        );
    }

    #[test]
    fn pinned_calculator_identity_wins_without_hiding_foreign_same_id() {
        let search = SearchService::new(App::new());
        let generation = Generation::from_raw(3);
        let mut calculator = Calculator::new(None);
        let calculated = calculator.rows(generation, "2+2");
        let mut echoed = calculated[0].clone();
        echoed.description = "Echoed calculator payload".to_owned();
        let mut foreign = echoed.clone();
        foreign.target = crikey_ui::ActionTarget::Result {
            owner: PluginId("native.other".to_owned()),
            item: result_identity(&foreign).1.clone(),
        };
        foreign.source.as_mut().unwrap().owner = PluginId("native.other".to_owned());
        foreign.label = "Foreign item with calculator's local ID".to_owned();
        let mut retained = RetainedRows::default();
        retained.set_calculated(generation, calculated.clone());
        retained.set_builtin(generation, vec![echoed.clone(), foreign.clone()]);
        retained.absorb(generation, RowSource::Native, &[echoed], false);
        let merged = retained.project_rows(&search, None).0;
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].target, calculated[0].target);
        assert_eq!(merged[0].description, calculated[0].description);
        assert_eq!(merged[1].target, foreign.target);
        assert_eq!(merged[1].label, foreign.label);
    }

    #[test]
    fn a_calculated_row_leads_the_frame_and_survives_an_asynchronous_fold() {
        let search = SearchService::new(App::new());
        let generation = Generation::from_raw(3);
        let mut calculator = Calculator::new(None);
        // Exactly what the query arm builds: the calculator's answer in its own
        // group, then the catalog's ranked rows.
        let mut retained = RetainedRows::default();
        retained.set_calculated(generation, calculator.rows(generation, "2+2"));
        retained.set_builtin(generation, vec![row("builtin.app", "app")]);
        retained.mark_pending(generation, RowSource::Legacy, true);

        // The legacy supervisor republishes the rows it was handed ahead of its
        // own. A fold that rebuilt the host's groups from that frame would have
        // to classify the calculated row correctly to keep it; keeping those
        // groups out of the fold entirely is what makes that impossible to get
        // wrong.
        let mut published = retained.project_rows(&search, None).0;
        published.push(row("legacy.files", "file"));
        retained.absorb(generation, RowSource::Legacy, &published, false);

        let merged = retained.project_rows(&search, None).0;
        let labels: Vec<&str> = merged.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["4", "app", "file"],
            "the calculated row leads the frame and outlives the legacy fold"
        );
        assert_eq!(merged[0].plugin_name, calculator::CALCULATOR_PLUGIN);
        assert!(
            !retained.pending(),
            "the calculator answers synchronously and never owes the frame anything"
        );
    }

    #[test]
    fn retained_rows_drop_a_superseded_generation() {
        let search = SearchService::new(App::new());
        let old = Generation::from_raw(1);
        let new = Generation::from_raw(2);
        let mut retained = RetainedRows::default();

        retained.absorb(old, RowSource::Legacy, &[row("legacy.old", "x")], false);
        // A newer generation's first fold drops every stale group first, so an
        // older generation's rows never cross the boundary. Kills the "reuse
        // retained rows across generations" mutation.
        retained.absorb(new, RowSource::Modern, &[row("modern.new", "y")], false);

        let sources: Vec<String> = retained
            .project_rows(&search, None)
            .0
            .iter()
            .map(|r| r.plugin_name.clone())
            .collect();
        assert_eq!(
            sources,
            vec!["modern.new"],
            "stale legacy rows from an older generation are dropped",
        );
    }

    /// A discovered application, as the host's own catalog publishes it.
    fn application(label: &str) -> Item {
        let owner = PluginId(APPLICATION_CATALOG_PLUGIN.to_owned());
        let category = crikey_core::Category::Application;
        Item {
            stable_id: crikey_core::ItemId::derived(&owner, &category, label),
            plugin_id: owner,
            category,
            label: label.to_owned(),
            description: String::new(),
            target: format!("/usr/bin/{label}"),
            search_terms: Vec::new(),
            icon_reference: None,
            argument_policy: crikey_core::ArgumentPolicy::Forbidden,
            hit_policy: crikey_core::HitPolicy::Recorded,
            score_hint: 0,
            metadata: Default::default(),
            actions: Vec::new(),
        }
    }

    /// A search service that has reached the query-accepting stage with
    /// `labels` in its application catalog.
    fn ranked_service(labels: &[&str]) -> SearchService {
        let mut service = SearchService::new(App::new());
        for (stage, next) in [
            (StartupStage::WindowAndHotkey, StartupStage::PersistedCatalog),
            (StartupStage::PersistedCatalog, StartupStage::AcceptQueries),
            (StartupStage::AcceptQueries, StartupStage::RequiredWorkers),
        ] {
            assert_eq!(service.complete_stage(stage), Ok(Some(next)));
        }
        service
            .replace_catalog(
                &PluginId(APPLICATION_CATALOG_PLUGIN.to_owned()),
                1,
                labels.iter().map(|label| application(label)).collect(),
            )
            .expect("the application catalog accepts its items");
        service
    }

    #[test]
    fn rapid_builtin_queries_cap_ranked_matches_before_one_item_intake_boundary() {
        let mut search = ranked_service(&["amber", "amethyst", "amaranth", "alpine"]);
        let owner = PluginId(APPLICATION_CATALOG_PLUGIN.into());
        let mut config = PipelineConfig::default();
        config.limits.max_items_per_query = 1;
        config.intake_limits.capacity_items = 1;
        config.intake_limits.capacity_batches = 1;
        let mut pipeline = QueryPipeline::new(config);
        pipeline
            .register_plugin(owner.clone(), application_provider_policy())
            .unwrap();
        let mut retained = RetainedRows {
            max_results: Some(1),
            ..RetainedRows::default()
        };
        let mut model = LauncherViewModel::new();
        model.activate();
        for (index, query) in ["a", "am", "amb", "a", "", "am", "no-match-at-all", "a"]
            .into_iter()
            .enumerate()
        {
            model.apply(crikey_ui::UiCommand::SetQuery(query.into()));
            // Adjacent keystrokes deliberately share a scheduler timestamp.
            let (generation, catalog) = admit_root_query(
                &mut search,
                &mut pipeline,
                &owner,
                &mut model,
                &mut retained,
                query,
                index as u64 / 2,
            )
            .unwrap();
            catalog.expect("bounded ranked builtin publication must settle without boundary refusal");
            if matches!(query, "a" | "am") {
                assert!(
                    search.results().len() > 1,
                    "exercise multiple genuine catalog matches"
                );
            }
            let expected = search.result_rows().first().map(|row| row.target.clone());
            publish_root_rows(&search, None, &mut retained, &mut model, generation, query, None);
            let frame = model.frame().unwrap();
            assert_eq!(
                frame.rows.first().map(|row| row.target.clone()),
                expected,
                "retain the first ranked match rather than discarding an oversized answer"
            );
            assert!(frame.rows.len() <= 1);
            assert!(!frame.pending_plugins);
            assert_eq!(pipeline.diagnostics().in_flight_requests, 0);
            assert_eq!(pipeline.intake_depth().batches, 0);
            assert!(pipeline.take_errors().is_empty());
        }
    }

    /// The file items a backend would produce for `names`, through the real
    /// mapping, so their ids, categories and actions are the ones the launcher
    /// actually has to rank.
    fn file_items(names: &[&str]) -> Vec<Item> {
        let hits: Vec<crikey_platform::FileHit> = names
            .iter()
            .map(|name| crikey_platform::FileHit {
                name: (*name).to_owned(),
                path: crikey_core::PlatformPath::from(std::path::PathBuf::from(format!("/home/user/{name}"))),
                kind: crikey_platform::FileKind::File,
                modified_unix_seconds: None,
            })
            .collect();
        crikey_platform::file_items(&PluginId(FILE_SEARCH_PLUGIN.to_owned()), &hits)
    }

    /// The whole point of ranking the two together.
    ///
    /// `mor` is a prefix of "Mortgage Analysis.pdf" and merely a substring of
    /// "Memory Diagnostics Tool". The match-method bands put a prefix above a
    /// substring, and the file category's lower weight is not enough to close
    /// that gap — but only if both are scored in the same pass. While file rows
    /// were concatenated after the catalog's, the application came first no
    /// matter what the user typed or how often they chose the file.
    #[test]
    fn a_better_matching_file_outranks_an_application() {
        let owner = PluginId(FILE_SEARCH_PLUGIN.to_owned());
        let mut search = ranked_service(&["Memory Diagnostics Tool"]);
        let generation = search.submit_query("mor").expect("the query is accepted");
        let mut retained = RetainedRows::default();
        retained.set_builtin(generation, search.result_rows());
        retained.mark_pending(generation, RowSource::Files, true);
        assert_eq!(
            retained
                .project_rows(&search, None)
                .0
                .iter()
                .map(|row| row.label.clone())
                .collect::<Vec<String>>(),
            ["Memory Diagnostics Tool"],
            "the catalog answers first, or this test proves nothing"
        );

        absorb_file_items(
            &mut search,
            &mut retained,
            &owner,
            file_provider::FileOutcome {
                generation,
                items: file_items(&["Mortgage Analysis.pdf"]),
                pending: false,
                state: crikey_app::OrdinaryProviderState::Matches,
            },
        );

        let labels: Vec<String> = retained
            .project_rows(&search, None)
            .0
            .iter()
            .map(|row| row.label.clone())
            .collect();
        assert_eq!(
            labels,
            ["Mortgage Analysis.pdf", "Memory Diagnostics Tool"],
            "a prefix-matching file outranks a substring-matching application"
        );
        assert!(!retained.pending(), "the merged answer settles the file source");
    }

    /// The merged file item is in the ranked answer, so `execute` finds it.
    ///
    /// This is what let the launcher drop its second execution path: the
    /// driver's own generation-scoped item store and the `execute_host_action`
    /// entry point it fed. Both existed only because a file item was not in
    /// `results`, and both would have been a second copy of the host-mediated
    /// gate to keep in step.
    ///
    /// Asserted through a *nonexistent* action rather than the real open, so
    /// the assertion is about the lookup and nothing on this machine is
    /// launched. The two refusals are the two answers to "is this item in the
    /// ranked answer at all".
    #[test]
    fn a_merged_file_item_is_found_by_the_execution_path() {
        let owner = PluginId(FILE_SEARCH_PLUGIN.to_owned());
        let mut search = ranked_service(&["Memory Diagnostics Tool"]);
        let generation = search.submit_query("mor").expect("the query is accepted");
        let items = file_items(&["Mortgage Analysis.pdf"]);
        let file_id = items[0].stable_id.clone();
        let absent = crikey_core::ItemId("no such item".to_owned());
        let action = crikey_core::ActionId("no such action".to_owned());

        let mut retained = RetainedRows::default();
        retained.set_builtin(generation, search.result_rows());
        absorb_file_items(
            &mut search,
            &mut retained,
            &owner,
            file_provider::FileOutcome {
                generation,
                items,
                pending: false,
                state: crikey_app::OrdinaryProviderState::Matches,
            },
        );

        let found = search
            .execute(&file_id, &action)
            .expect_err("the action does not exist");
        assert!(
            found.to_string().contains("action"),
            "a merged file item must be found in the ranked answer and refused on its action, got {found}"
        );
        let missing = search
            .execute(&absent, &action)
            .expect_err("the item does not exist");
        assert!(
            missing.to_string().contains("result"),
            "an item that is not in the answer is refused on the item, got {missing}"
        );
    }

    /// A file item that does not answer the current query is dropped, not
    /// ranked to the bottom.
    #[test]
    fn a_file_that_does_not_match_the_query_is_not_shown() {
        let owner = PluginId(FILE_SEARCH_PLUGIN.to_owned());
        let mut search = ranked_service(&["Memory Diagnostics Tool"]);
        let generation = search.submit_query("mor").expect("the query is accepted");
        let mut retained = RetainedRows::default();
        retained.set_builtin(generation, search.result_rows());

        absorb_file_items(
            &mut search,
            &mut retained,
            &owner,
            file_provider::FileOutcome {
                generation,
                items: file_items(&["Mortgage Analysis.pdf", "budget.ods"]),
                pending: false,
                state: crikey_app::OrdinaryProviderState::Matches,
            },
        );

        let labels: Vec<String> = retained
            .project_rows(&search, None)
            .0
            .iter()
            .map(|row| row.label.clone())
            .collect();
        assert_eq!(
            labels,
            ["Mortgage Analysis.pdf", "Memory Diagnostics Tool"],
            "a file the query does not match contributes no row at all"
        );
    }

    /// A late file batch must not move what the user has selected.
    ///
    /// Driven through the view model's own publish path, because that is where
    /// the anchoring lives: the selection follows its `ItemId` wherever the
    /// republished rows put it. Ranking file items in reorders the list under
    /// the user's cursor far more readily than appending them ever did, so this
    /// is the property that had to survive the change.
    #[test]
    fn a_late_file_batch_does_not_move_the_selection() {
        let owner = PluginId(FILE_SEARCH_PLUGIN.to_owned());
        let mut search = ranked_service(&["Memory Diagnostics Tool", "Morse Trainer"]);
        let mut view_model = LauncherViewModel::new();
        view_model.activate();
        let Some(UiEffect::Query(raw)) = view_model.apply(crikey_ui::UiCommand::SetQuery("mor".to_owned()))
        else {
            panic!("typing a query asks the host to run it");
        };

        let generation = search.submit_query(&raw).expect("the query is accepted");
        view_model.begin_generation(generation);
        let mut retained = RetainedRows::default();
        retained.set_builtin(generation, search.result_rows());
        retained.mark_pending(generation, RowSource::Files, true);
        publish_projected_rows(&search, &retained, &mut view_model, generation);

        // The user moves off the first row while the file search is still out.
        // Row 1 is the substring match, which the merge will push down a place.
        view_model.apply(crikey_ui::UiCommand::SelectNext);
        let selected = view_model
            .frame()
            .expect("the selection is a change worth drawing");
        assert_eq!(selected.selected, 1);
        let chosen = selected.rows[1].target.clone();

        absorb_file_items(
            &mut search,
            &mut retained,
            &owner,
            file_provider::FileOutcome {
                generation,
                items: file_items(&["Mortgage Analysis.pdf"]),
                pending: false,
                state: crikey_app::OrdinaryProviderState::Matches,
            },
        );
        publish_projected_rows(&search, &retained, &mut view_model, generation);

        let frame = view_model.frame().expect("the merged answer is a new frame");
        assert_eq!(
            frame
                .rows
                .iter()
                .map(|row| row.label.as_str())
                .collect::<Vec<&str>>(),
            [
                "Morse Trainer",
                "Mortgage Analysis.pdf",
                "Memory Diagnostics Tool"
            ],
            "the file really did land above the row the user was on, or this test proves nothing"
        );
        assert_eq!(
            frame.selected, 2,
            "the selection followed its item down the list rather than staying at index 1"
        );
        assert_eq!(
            frame.rows[frame.selected].target, chosen,
            "the selection stays on the item the user chose, wherever the merge moved it"
        );
    }

    // -----------------------------------------------------------------------
    // Startup recovery: when this launch counts as ready (spec 24.2)
    // -----------------------------------------------------------------------

    /// A private directory removed when the test that made it ends.
    struct Scratch {
        path: std::path::PathBuf,
    }

    impl Scratch {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("crikey-cli-{label}-{}-{unique}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("the scratch directory is creatable");
            Self { path }
        }

        fn journal(&self) -> std::path::PathBuf {
            self.path.join("startup.json")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
    #[cfg(unix)]
    #[test]
    fn private_cache_rejects_a_symlink_leaf() {
        let scratch = Scratch::new("private-cache-symlink");
        let target = scratch.path.join("target");
        let link = scratch.path.join("link");
        std::fs::create_dir(&target).expect("the cache target is creatable");
        std::os::unix::fs::symlink(&target, &link).expect("the cache symlink is creatable");

        assert!(
            create_private_dir(&link).is_err(),
            "a trust-root helper must not follow a symlink to another directory"
        );
    }

    #[test]
    fn invalid_privacy_state_cannot_start_configured_disabled_eager_providers() {
        use crikey_app::PipelineConfig;
        use crikey_platform::{DirectoryConvention, DirectoryEnvironment};
        let scratch = Scratch::new("privacy-eager-admission");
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
            env.set(key, scratch.path.as_os_str())
        });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap();
        let native_root = directories.plugin_dir(PluginKind::Native);
        let modern_root = directories.plugin_dir(PluginKind::Modern);
        let native = native_root.join("disabled-eager");
        let modern = modern_root.join("disabled-eager");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::create_dir_all(&modern).unwrap();
        let executable = native_fixture::native_conformance_binary()
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        std::fs::write(native.join("crikey.toml"), format!(
            "manifest-version = 1\n[plugin]\nid = \"disabled-eager\"\nname = \"Disabled native\"\nversion = \"1.0.0\"\nruntime = \"native\"\nentrypoint = \"{executable}\"\n[performance]\nstartup = \"eager\"\n"
        )).unwrap();
        std::fs::write(native.join("conformance-mode"), "echo").unwrap();
        std::fs::write(modern.join("crikey.toml"),
            "manifest-version = 1\n[plugin]\nid = \"disabled-eager\"\nname = \"Disabled modern\"\nversion = \"1.0.0\"\nruntime = \"python\"\nentrypoint = \"preview_plugin:WithoutPreview\"\n[performance]\nstartup = \"eager\"\n[python]\nrequires-python = \">=3.12\"\n").unwrap();
        std::fs::write(
            modern.join("preview_plugin.py"),
            include_str!("../../../compatibility/test-plugins/modern-preview/preview_plugin.py"),
        )
        .unwrap();
        std::fs::write(directories.config_dir().join("config.toml"),
            "[plugins.native.disabled-eager]\nenabled = false\n[plugins.modern.disabled-eager]\nenabled = false\n").unwrap();
        // This valid pre-fault read is only the disabled-policy control; it is
        // never reused as fallback configuration after privacy becomes invalid.
        let disabled = DisabledPlugins::from_ids(
            ConfigStore::load_with_policy(&directories, None)
                .expect("valid disabled configuration")
                .disabled_plugins(),
        );
        let native_id = PluginId("native.disabled-eager".into());
        let modern_id = PluginId("modern.disabled-eager".into());
        // Positive controls: these exact eager packages really reach successful
        // worker initialization when admitted without the disabled policy.
        let mut native_pipeline = QueryPipeline::new(PipelineConfig::default());
        let mut native_control = NativeProvider::load(
            &mut native_pipeline,
            &launcher_plugin_roots(&StartupMode::Normal, true, &[native_root.clone()]),
            &DisabledPlugins::default(),
        );
        assert_eq!(
            native_control.plugins(),
            &[native_id.clone()],
            "{:?}",
            native_control.unavailable()
        );
        native_control.shutdown(0);
        let mut modern_pipeline = QueryPipeline::new(PipelineConfig::default());
        let mut modern_control = ModernProvider::load(
            &mut modern_pipeline,
            &launcher_plugin_roots(&StartupMode::Normal, true, &[modern_root.clone()]),
            None,
            scratch.path.join("modern-control-cache"),
            &DisabledPlugins::default(),
        );
        assert_eq!(
            modern_control.plugins(),
            &[modern_id.clone()],
            "{:?}",
            modern_control.unavailable()
        );
        modern_control.shutdown(0);
        let mut native_disabled = NativeProvider::load(
            &mut QueryPipeline::new(PipelineConfig::default()),
            &[native_root.clone()],
            &disabled,
        );
        assert!(native_disabled.plugins().is_empty());
        assert!(native_disabled
            .unavailable()
            .iter()
            .any(|entry| entry.plugin.as_ref() == Some(&native_id)
                && entry.reason == crikey_app::DISABLED_BY_CONFIGURATION));
        native_disabled.shutdown(0);
        let mut modern_disabled = ModernProvider::load(
            &mut QueryPipeline::new(PipelineConfig::default()),
            &[modern_root.clone()],
            None,
            scratch.path.join("modern-disabled-cache"),
            &disabled,
        );
        assert!(modern_disabled.plugins().is_empty());
        assert!(modern_disabled
            .unavailable()
            .iter()
            .any(|entry| entry.plugin.as_ref() == Some(&modern_id)
                && entry.reason == crikey_app::DISABLED_BY_CONFIGURATION));
        modern_disabled.shutdown(0);
        std::fs::write(
            directories.config_dir().join(".configuration-privacy.json"),
            r#"{"version":"eager-privacy-canary"}"#,
        )
        .unwrap();
        let unavailable = LauncherConfiguration::load(&directories, &[]).ok();
        assert!(unavailable.is_none());
        let mut native_refused = NativeProvider::load(
            &mut QueryPipeline::new(PipelineConfig::default()),
            &launcher_plugin_roots(&StartupMode::Normal, unavailable.is_some(), &[native_root]),
            &DisabledPlugins::default(),
        );
        let mut modern_refused = ModernProvider::load(
            &mut QueryPipeline::new(PipelineConfig::default()),
            &launcher_plugin_roots(&StartupMode::Normal, unavailable.is_some(), &[modern_root]),
            None,
            scratch.path.join("modern-refused-cache"),
            &DisabledPlugins::default(),
        );
        assert!(
            native_refused.plugins().is_empty() && native_refused.unavailable().is_empty(),
            "unavailable policy must refuse discovery, not start a disabled native worker"
        );
        assert!(
            modern_refused.plugins().is_empty() && modern_refused.unavailable().is_empty(),
            "unavailable policy must refuse discovery, not start a disabled modern worker"
        );
        native_refused.shutdown(0);
        modern_refused.shutdown(0);
    }

    /// A launch in progress whose journal already carries one failure short of
    /// the safe-mode threshold, with this attempt recorded on disk.
    ///
    /// One more unfinished attempt is exactly what tips the next launch into
    /// safe mode, so the two tests below read a mode rather than a counter:
    /// `SafeMode` means this launch was never credited as ready, `Normal`
    /// means it was.
    fn ledger_mid_startup(path: &std::path::Path) -> Rc<RefCell<StartupLedger>> {
        for _ in 1..crikey_app::SAFE_MODE_AFTER_FAILURES {
            let mut earlier = StartupJournal::load(path);
            earlier.begin_startup(&[]);
            earlier.save().expect("the scratch journal is writable");
        }
        let mut journal = StartupJournal::load(path);
        journal.begin_startup(&[PluginId(APPLICATION_CATALOG_PLUGIN.to_owned())]);
        journal.save().expect("the scratch journal is writable");
        StartupLedger::new(Some(journal))
    }

    /// The mode the *next* launch would be admitted under, read from disk.
    fn next_launch_mode(path: &std::path::Path) -> StartupMode {
        StartupJournal::load(path).begin_startup(&[])
    }

    /// A renderer that dies in `GraphicsState::new` delivers no event, and that
    /// launch must stay counted as a failure so the loop reaches safe mode.
    ///
    /// Kills the mutation that marks ready beside `request_activation`: a
    /// queued activation is not a started renderer, and crediting it persists
    /// zero failures for every launch that dies in renderer startup.
    #[test]
    fn a_launch_whose_renderer_never_delivers_an_event_stays_recorded_as_a_failure() {
        let scratch = Scratch::new("renderer-never-started");
        let path = scratch.journal();
        let ledger = ledger_mid_startup(&path);

        let mut callback = ready_on_first_event(Rc::clone(&ledger), |_| {
            unreachable!("this renderer never reached its event loop")
        });
        let _ = &mut callback;

        assert_eq!(
            next_launch_mode(&path),
            StartupMode::SafeMode {
                consecutive_failures: crikey_app::SAFE_MODE_AFTER_FAILURES
            },
            "a repeated renderer-startup crash must reach safe mode",
        );
    }

    /// The first event the running event loop delivers marks the launch ready,
    /// and is still passed through to the launcher's own handler.
    #[test]
    fn the_first_event_from_the_running_event_loop_marks_the_launch_ready() {
        let scratch = Scratch::new("renderer-started");
        let path = scratch.journal();
        let ledger = ledger_mid_startup(&path);

        let seen = Rc::new(RefCell::new(Vec::new()));
        let recorder = Rc::clone(&seen);
        let mut callback = ready_on_first_event(Rc::clone(&ledger), move |event| {
            recorder.borrow_mut().push(event);
        });
        callback(NativeLauncherEvent::Activated);

        assert_eq!(
            next_launch_mode(&path),
            StartupMode::Normal,
            "a renderer that reached its event loop clears the failure run",
        );
        assert!(
            matches!(seen.borrow().as_slice(), [NativeLauncherEvent::Activated]),
            "the readiness wrapper still delivers the event it observed",
        );
    }

    /// Each provider's plugins are on disk before the next provider loads, so a
    /// crash between two of them names what was active at that moment.
    ///
    /// Kills the mutation that records the plugin set only once, after all
    /// three providers are up: everything that crashed earlier then leaves a
    /// record naming only the built-in catalog.
    #[test]
    fn plugins_are_recorded_as_each_provider_becomes_active_without_charging_a_second_attempt() {
        let scratch = Scratch::new("provider-progress");
        let path = scratch.journal();
        let ledger = ledger_mid_startup(&path);
        let builtin = PluginId(APPLICATION_CATALOG_PLUGIN.to_owned());
        let legacy = PluginId("legacy.alpha".to_owned());

        ledger
            .borrow_mut()
            .record_active(&[builtin.clone(), legacy.clone()]);

        let recorded = StartupJournal::load(&path);
        assert_eq!(
            recorded.active_during_abnormal_shutdown(),
            [builtin, legacy],
            "a crash after the legacy provider must name the legacy plugin too",
        );
        assert_eq!(
            next_launch_mode(&path),
            StartupMode::SafeMode {
                consecutive_failures: crikey_app::SAFE_MODE_AFTER_FAILURES
            },
            "refreshing the plugin set repeats the verdict; it never charges a second attempt",
        );
    }

    /// The failure this clamp exists for. Recency is scored as
    /// `now - last_selected`, saturating at zero, so a clock that steps
    /// backwards makes every recent selection look like it happened in the
    /// future: the subtraction saturates and every item collapses to the same
    /// maximum recency, which is the ranking going flat exactly when the user
    /// notices. Kills the obvious implementation, `set_history_time(now())`.
    #[test]
    fn a_backwards_clock_step_never_lowers_the_history_time() {
        let mut clock = HistoryClock::default();

        assert_eq!(clock.observe(1_700_000_000), 1_700_000_000);
        assert_eq!(
            clock.observe(1_699_000_000),
            1_700_000_000,
            "an NTP correction that moves the clock back must not move ranking back"
        );
        assert_eq!(
            clock.observe(0),
            1_700_000_000,
            "a clock that cannot be read at all reads as the epoch and must be ignored"
        );
        assert_eq!(
            clock.observe(1_700_000_042),
            1_700_000_042,
            "the clamp must resume tracking once the clock passes the highest value seen"
        );
    }

    /// The clock must start from real wall time rather than the zero a fresh
    /// `SearchService` holds: at zero, every restored selection is dated
    /// decades in the future and the recency term contributes nothing at all.
    #[test]
    fn the_history_clock_starts_from_real_wall_clock_seconds() {
        // 2020-01-01, comfortably after any plausible build and before any
        // plausible run, so this cannot rot into a tautology.
        const AFTER_2020: u64 = 1_577_836_800;

        let mut clock = HistoryClock::default();
        assert!(
            clock.advance() > AFTER_2020,
            "the first sample must be a real Unix timestamp"
        );
    }

    #[test]
    fn declared_rows_keep_reference_identity_without_superseding_ordinary_sources() {
        let search = SearchService::new(App::new());
        let generation = Generation::from_raw(1);
        let ordinary = row("native.owner", "same item");
        let mut first = ordinary.clone();
        first.target = crikey_ui::ActionTarget::Command(crikey_core::CommandRef {
            provider_id: PluginId("native.owner".into()),
            command_id: "first".into(),
        });
        let mut second = first.clone();
        second.target = crikey_ui::ActionTarget::Command(crikey_core::CommandRef {
            provider_id: PluginId("native.owner".into()),
            command_id: "second".into(),
        });
        let mut retained = RetainedRows::default();
        retained.set_builtin(generation, vec![ordinary.clone()]);
        retained.set_commands(generation, vec![second.clone(), first.clone(), second.clone()]);
        let merged = retained.project_rows(&search, None).0;
        assert_eq!(
            merged.iter().map(|row| &row.target).collect::<Vec<_>>(),
            vec![&ordinary.target, &second.target, &first.target]
        );
        retained.max_results = Some(2);
        assert_eq!(retained.project_rows(&search, None).0.len(), 2);
        retained.begin(Generation::from_raw(2));
        assert_eq!(retained.max_results, Some(2));
    }

    #[test]
    fn aliases_precede_ordinary_rows_before_one_result_cap_and_deduplication() {
        let search = SearchService::new(App::new());
        let generation = Generation::from_raw(1);
        let ordinary = row("owner", "ordinary");
        let mut alias = row("owner", "canonical");
        alias.target = crikey_ui::ActionTarget::Command(crikey_core::CommandRef {
            provider_id: PluginId("owner".into()),
            command_id: "command".into(),
        });
        alias.command_state = Some(crikey_ui::CommandRowState {
            registry_revision: 1,
            preference_revision: 1,
            available: true,
            unavailable_reason: None,
            favorite: None,
            favorite_count: 0,
            hidden: false,
            fallback: None,
            fallback_count: 0,
            aliases: vec!["go".into()],
            hotkey: None,
            argument_policy: crikey_core::ArgumentPolicy::Forbidden,
            argument: None,
            ranking_reset_available: true,
        });
        let mut retained = RetainedRows::default();
        retained.set_builtin(generation, vec![ordinary]);
        retained.set_commands(generation, vec![alias.clone(), alias.clone()]);
        retained.alias_query = "go".into();
        retained.max_results = Some(1);
        assert_eq!(retained.project_rows(&search, None).0[0].target, alias.target);
        retained.max_results = None;
        assert_eq!(
            retained.project_rows(&search, None).0.len(),
            2,
            "alias is not repeated in the ordinary command group"
        );
    }

    #[test]
    fn sections_group_only_within_exact_prefix_and_ordinary_precedence_tiers() {
        use crikey_core::result_presentation::{ItemPresentation, ResultPresentation, Section, SectionId};
        use crikey_core::structured_arguments::OwnedItem;
        let runtime = Arc::new(PageRuntime::default());
        let search = page_service(&runtime);
        let owner = PluginId("test.page".into());
        let generation = Generation::from_raw(1);
        let mut exact = row(&owner.0, "exact");
        exact.target = crikey_ui::ActionTarget::Command(crikey_core::CommandRef {
            provider_id: owner.clone(),
            command_id: "exact".into(),
        });
        exact.command_state = Some(crikey_ui::CommandRowState {
            registry_revision: 1,
            preference_revision: 1,
            available: true,
            unavailable_reason: None,
            favorite: None,
            favorite_count: 0,
            hidden: false,
            fallback: None,
            fallback_count: 0,
            aliases: vec!["GO".into()],
            hotkey: None,
            argument_policy: crikey_core::ArgumentPolicy::Forbidden,
            argument: None,
            ranking_reset_available: false,
        });
        let mut prefix = exact.clone();
        prefix.target = crikey_ui::ActionTarget::Command(crikey_core::CommandRef {
            provider_id: owner.clone(),
            command_id: "prefix".into(),
        });
        prefix.source.as_mut().unwrap().item = ItemId("prefix".into());
        prefix.command_state.as_mut().unwrap().aliases = vec!["gopher".into()];
        let ordinary = row(&owner.0, "ordinary");
        let items: Vec<_> = ["exact", "prefix", "ordinary"]
            .into_iter()
            .map(|id| Item {
                stable_id: ItemId(id.into()),
                plugin_id: owner.clone(),
                category: crikey_core::Category::Command,
                label: id.into(),
                description: String::new(),
                target: String::new(),
                search_terms: Vec::new(),
                icon_reference: None,
                argument_policy: crikey_core::ArgumentPolicy::Forbidden,
                hit_policy: crikey_core::HitPolicy::Ignored,
                score_hint: 0,
                metadata: Default::default(),
                actions: Vec::new(),
            })
            .collect();
        runtime
            .roots
            .lock()
            .unwrap()
            .publish(
                owner.clone(),
                crikey_app::RootSource::Suggestion {
                    generation,
                    producer: 1,
                },
                &items,
                ResultPresentation {
                    sections: vec![
                        Section {
                            id: SectionId("shared".into()),
                            label: "Shared".into(),
                        },
                        Section {
                            id: SectionId("prefix".into()),
                            label: "Prefix".into(),
                        },
                    ],
                    items: items
                        .iter()
                        .map(|item| ItemPresentation {
                            target: OwnedItem {
                                owner: owner.clone(),
                                item: item.stable_id.clone(),
                            },
                            section: Some(SectionId(
                                if item.stable_id.0 == "prefix" {
                                    "prefix"
                                } else {
                                    "shared"
                                }
                                .into(),
                            )),
                            scopes: Vec::new(),
                            image: None,
                        })
                        .collect(),
                    ..Default::default()
                },
            )
            .unwrap();
        let source = crikey_app::RootSource::Suggestion {
            generation,
            producer: 1,
        };
        let mut ordinary_rows = vec![ordinary.clone()];
        let mut commands = vec![exact.clone(), prefix.clone()];
        stamp_publication(&runtime, &source, &mut ordinary_rows);
        stamp_publication(&runtime, &source, &mut commands);
        let mut retained = RetainedRows::default();
        retained.set_builtin(generation, ordinary_rows);
        retained.set_commands(generation, commands);
        retained.alias_query = "go".into();
        let (rows, headers) = retained.project_rows(&search, None);
        assert_eq!(
            rows.iter().map(|row| &row.target).collect::<Vec<_>>(),
            [&exact.target, &prefix.target, &ordinary.target]
        );
        assert_eq!(
            headers
                .iter()
                .map(|header| (header.row, header.label.as_str()))
                .collect::<Vec<_>>(),
            [(0, "Shared"), (1, "Prefix"), (2, "Shared")]
        );
        retained.max_results = Some(2);
        let (rows, headers) = retained.project_rows(&search, None);
        assert_eq!(
            rows.iter().map(|row| &row.target).collect::<Vec<_>>(),
            [&exact.target, &prefix.target]
        );
        assert_eq!(
            headers.iter().map(|header| header.row).collect::<Vec<_>>(),
            [0, 1]
        );
    }

    #[test]
    fn winning_suggestion_without_membership_cannot_inherit_catalog_scope() {
        use crikey_core::result_presentation::{
            ItemPresentation, ResultPresentation, Scope, ScopeId, Section, SectionId,
        };
        use crikey_core::structured_arguments::OwnedItem;
        let runtime = Arc::new(PageRuntime::default());
        let search = page_service(&runtime);
        let owner = PluginId("test.page".into());
        let generation = Generation::from_raw(1);
        let local = ScopeId("local".into());
        let source = crikey_app::RootSource::Catalog(crikey_app::DeclaredCommandSource {
            instance: 1,
            generation: Generation::ZERO,
            producer: 7,
            publication: 1,
        });
        let items: Vec<_> = ["x", "y", "catalog-only"]
            .into_iter()
            .map(|id| Item {
                stable_id: ItemId(id.into()),
                plugin_id: owner.clone(),
                category: crikey_core::Category::Command,
                label: id.into(),
                description: String::new(),
                target: String::new(),
                search_terms: Vec::new(),
                icon_reference: None,
                argument_policy: crikey_core::ArgumentPolicy::Forbidden,
                hit_policy: crikey_core::HitPolicy::Ignored,
                score_hint: 0,
                metadata: Default::default(),
                actions: Vec::new(),
            })
            .collect();
        let membership = |item: &Item| ItemPresentation {
            target: OwnedItem {
                owner: owner.clone(),
                item: item.stable_id.clone(),
            },
            section: Some(SectionId("commands".into())),
            scopes: vec![local.clone()],
            image: None,
        };
        let presentation = |members: Vec<ItemPresentation>| ResultPresentation {
            sections: vec![Section {
                id: SectionId("commands".into()),
                label: "Commands".into(),
            }],
            scopes: vec![Scope {
                id: local.clone(),
                label: "Local".into(),
            }],
            items: members,
            ..Default::default()
        };
        runtime
            .roots
            .lock()
            .unwrap()
            .publish(
                owner.clone(),
                source.clone(),
                &items,
                presentation(items.iter().map(membership).collect()),
            )
            .unwrap();
        let scope = crikey_ui::ScopeIdentity {
            owner: owner.clone(),
            id: local.clone(),
            source: crikey_app::root_publication_identity(&source),
        };
        let mut catalog: Vec<_> = items
            .iter()
            .map(|item| row(&owner.0, &item.stable_id.0))
            .collect();
        stamp_publication(&runtime, &source, &mut catalog);
        let mut retained = RetainedRows::default();
        retained.set_builtin(generation, catalog.clone());
        assert_eq!(retained.project_rows(&search, Some(&scope)).0.len(), 3);
        // Terminal accepted suggestion X wins its catalog identity, but has no
        // sidecar entry. Its correctly marked sibling Y must remain discoverable.
        runtime
            .roots
            .lock()
            .unwrap()
            .publish(
                owner.clone(),
                crikey_app::RootSource::Suggestion {
                    generation,
                    producer: 7,
                },
                &items[..2],
                presentation(vec![membership(&items[1])]),
            )
            .unwrap();
        // The sidecar is already ahead, but the actual accepted rows are still
        // catalog rows. Projection must not change before row admission.
        let (ahead, _) = retained.project_rows(&search, Some(&scope));
        assert!(matches!(&ahead[0].source.as_ref().unwrap().kind,
            crikey_ui::ResultSourceKind::Publication(publication)
                if publication.identity == crikey_app::root_publication_identity(&source)));
        assert_eq!(
            ahead
                .iter()
                .map(|row| row.source.as_ref().unwrap().item.0.as_str())
                .collect::<Vec<_>>(),
            ["x", "y", "catalog-only"]
        );
        let mut suggestions = catalog[..2].to_vec();
        suggestions[0].label = "Winning X".into();
        stamp_publication(
            &runtime,
            &crikey_app::RootSource::Suggestion {
                generation,
                producer: 7,
            },
            &mut suggestions,
        );
        retained.absorb(generation, RowSource::Modern, &suggestions, false);
        let (scoped, _) = retained.project_rows(&search, Some(&scope));
        assert_eq!(
            scoped
                .iter()
                .map(|row| row.source.as_ref().unwrap().item.0.as_str())
                .collect::<Vec<_>>(),
            ["catalog-only", "y"]
        );
        let (all, headers) = retained.project_rows(&search, None);
        let winning = all.iter().position(|row| row.label == "Winning X").unwrap();
        assert_eq!(
            all.iter()
                .filter(|row| row.source.as_ref().unwrap().item.0 == "x")
                .count(),
            1
        );
        assert!(headers.iter().all(|header| header.row != winning));
        assert_eq!(all[winning].target, suggestions[0].target);
        // Reverse the race: the accepted suggestion rows still own the old
        // metadata even after a later publication replaces the live sidecar.
        runtime
            .roots
            .lock()
            .unwrap()
            .publish(
                owner.clone(),
                crikey_app::RootSource::Suggestion {
                    generation: Generation::from_raw(2),
                    producer: 7,
                },
                &items[..2],
                presentation(vec![membership(&items[0])]),
            )
            .unwrap();
        let (retained_scope, _) = retained.project_rows(&search, Some(&scope));
        assert_eq!(
            retained_scope
                .iter()
                .map(|row| row.source.as_ref().unwrap().item.0.as_str())
                .collect::<Vec<_>>(),
            ["catalog-only", "y"]
        );
        let (_, retained_headers) = retained.project_rows(&search, None);
        assert!(retained_headers.iter().all(|header| header.row != winning));
        assert!(matches!(&suggestions[0].source.as_ref().unwrap().kind,
            crikey_ui::ResultSourceKind::Publication(publication)
                if publication.identity == crikey_ui::PublicationIdentity::Suggestion { generation, producer: 7 }));
    }

    #[test]
    fn saved_home_and_fallback_order_survives_catalog_sections_in_final_model() {
        use crikey_app::{CatalogBuild, ModernCommandSnapshot, ModernCommandStatus, ModernOwnerCommands};
        use crikey_core::result_presentation::{ItemPresentation, ResultPresentation, Section, SectionId};
        use crikey_core::structured_arguments::OwnedItem;
        use crikey_core::{
            ArgumentPolicy, CommandAvailability, CommandDeclaration, CommandRef, ExecutableTarget,
        };
        use std::collections::BTreeMap;
        let runtime = Arc::new(PageRuntime::default());
        let mut search = page_service(&runtime);
        for stage in [
            StartupStage::WindowAndHotkey,
            StartupStage::PersistedCatalog,
            StartupStage::AcceptQueries,
        ] {
            search.complete_stage(stage).unwrap();
        }
        let owner = PluginId("test.page".into());
        let references: Vec<_> = ["a", "b", "c", "recent"]
            .into_iter()
            .map(|id| CommandRef {
                provider_id: owner.clone(),
                command_id: id.into(),
            })
            .collect();
        let items: Vec<_> = references
            .iter()
            .map(|reference| Item {
                stable_id: ItemId(reference.command_id.clone()),
                plugin_id: owner.clone(),
                category: crikey_core::Category::Command,
                label: reference.command_id.clone(),
                description: String::new(),
                target: String::new(),
                search_terms: Vec::new(),
                icon_reference: None,
                argument_policy: ArgumentPolicy::Required,
                hit_policy: crikey_core::HitPolicy::Ignored,
                score_hint: 0,
                metadata: Default::default(),
                actions: Vec::new(),
            })
            .collect();
        CatalogBuild {
            plugin: owner.clone(),
            instance: 1,
            generation: Generation::ZERO,
            items: items.clone(),
            persist: false,
        }
        .publish(&mut search)
        .unwrap();
        search
            .intake_modern_commands(&ModernCommandSnapshot {
                revision: 1,
                owners: BTreeMap::from([(
                    owner.clone(),
                    Arc::new(ModernOwnerCommands {
                        request_id: 1,
                        instance: 1,
                        generation: Generation::ZERO,
                        incarnation: 7,
                        status: ModernCommandStatus::Ready,
                        declarations: references
                            .iter()
                            .map(|reference| CommandDeclaration {
                                reference: reference.clone(),
                                label: reference.command_id.clone(),
                                executable_target: ExecutableTarget::Item {
                                    item_id: ItemId(reference.command_id.clone()),
                                    action_id: None,
                                },
                                availability: CommandAvailability::Available,
                                argument_policy: ArgumentPolicy::Required,
                            })
                            .collect(),
                    }),
                )]),
            })
            .unwrap();
        runtime
            .roots
            .lock()
            .unwrap()
            .publish(
                owner.clone(),
                crikey_app::RootSource::Catalog(crikey_app::DeclaredCommandSource {
                    instance: 1,
                    generation: Generation::ZERO,
                    producer: 7,
                    publication: 1,
                }),
                &items,
                ResultPresentation {
                    sections: ["one", "two"]
                        .into_iter()
                        .map(|id| Section {
                            id: SectionId(id.into()),
                            label: id.into(),
                        })
                        .collect(),
                    items: items
                        .iter()
                        .map(|item| ItemPresentation {
                            target: OwnedItem {
                                owner: owner.clone(),
                                item: item.stable_id.clone(),
                            },
                            section: Some(SectionId(
                                if item.stable_id.0 == "b" { "two" } else { "one" }.into(),
                            )),
                            scopes: Vec::new(),
                            image: None,
                        })
                        .collect(),
                    ..Default::default()
                },
            )
            .unwrap();
        // Freeze the same admitted catalog publication used by these commands.
        search
            .accept_command_catalog(&owner, 1, Generation::ZERO)
            .unwrap();
        let mut preferences = (*search.command_preferences_snapshot()).clone();
        preferences.revision += 1;
        preferences.preferences.favorites = references[..3].to_vec();
        preferences.preferences.fallbacks = references[..3].to_vec();
        search.publish_command_preferences(Arc::new(preferences));
        search.record_host_command_success(&references[3]).unwrap();
        let mut model = LauncherViewModel::new();
        model.activate();
        // Composition requires the generation actually admitted by SearchService,
        // not an independently fabricated renderer generation.
        let generation = search.submit_query("").unwrap();
        model.begin_generation(generation);
        let mut retained = RetainedRows::default();
        let mut home = crikey_app::CommandCompositionContext::root(generation, "");
        home.compact = false;
        retained.set_commands(generation, search.compose_command_rows(home));
        publish_projected_rows(&search, &retained, &mut model, generation);
        let frame = model.frame().unwrap();
        assert_eq!(
            frame
                .rows
                .iter()
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c", "recent"]
        );
        assert_eq!(
            frame
                .navigation
                .section_headers
                .iter()
                .map(|header| (header.row, header.label.as_str()))
                .collect::<Vec<_>>(),
            [(0, "one"), (1, "two"), (2, "one")]
        );
        let literal = "unmatched literal";
        model.apply(crikey_ui::UiCommand::SetQuery(literal.into()));
        let generation = search.submit_query(literal).unwrap();
        model.begin_generation(generation);
        let fallback = compose_fallback_search(
            literal,
            model.view().unwrap().0,
            generation,
            crikey_app::OrdinaryProviderState::Empty,
            &[],
        )
        .unwrap();
        publish_root_rows(
            &search,
            None,
            &mut retained,
            &mut model,
            generation,
            literal,
            Some(&fallback),
        );
        let frame = model.frame().unwrap();
        assert_eq!(
            frame
                .rows
                .iter()
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(
            frame
                .navigation
                .section_headers
                .iter()
                .map(|header| (header.row, header.label.as_str()))
                .collect::<Vec<_>>(),
            [(0, "one"), (1, "two"), (2, "one")]
        );
        // Ordinary rows still globally group by section.
        retained.set_commands(generation, Vec::new());
        let mut ordinary_rows: Vec<_> = items[..3]
            .iter()
            .map(|item| row(&owner.0, &item.stable_id.0))
            .collect();
        stamp_publication(
            &runtime,
            &crikey_app::RootSource::Catalog(crikey_app::DeclaredCommandSource {
                instance: 1,
                generation: Generation::ZERO,
                producer: 7,
                publication: 1,
            }),
            &mut ordinary_rows,
        );
        retained.set_builtin(generation, ordinary_rows);
        publish_projected_rows(&search, &retained, &mut model, generation);
        assert_eq!(
            model
                .frame()
                .unwrap()
                .rows
                .iter()
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>(),
            ["a", "c", "b"]
        );
    }

    #[test]
    fn unused_publication_declarations_do_not_block_settings_and_back() {
        use crikey_app::CatalogBuild;
        use crikey_core::result_presentation::{
            ItemPresentation, ResultPresentation, Scope, ScopeId, Section, SectionId,
        };
        use crikey_core::structured_arguments::OwnedItem;
        let runtime = Arc::new(PageRuntime::default());
        let owners: Vec<_> = (0..4)
            .map(|index| PluginId(format!("native.compact-{index}")))
            .collect();
        let mut router = PluginActionRouter::default();
        router.register(owners.clone(), runtime.clone()).unwrap();
        let mut search = SearchService::new(App::new());
        search.set_plugin_action_router(Arc::new(router));
        for stage in [
            StartupStage::WindowAndHotkey,
            StartupStage::PersistedCatalog,
            StartupStage::AcceptQueries,
        ] {
            search.complete_stage(stage).unwrap();
        }
        for owner in &owners {
            let item = Item {
                stable_id: ItemId("needle".into()),
                plugin_id: owner.clone(),
                category: crikey_core::Category::Command,
                label: "Needle".into(),
                description: String::new(),
                target: String::new(),
                search_terms: Vec::new(),
                icon_reference: None,
                argument_policy: crikey_core::ArgumentPolicy::Forbidden,
                hit_policy: crikey_core::HitPolicy::Ignored,
                score_hint: 0,
                metadata: Default::default(),
                actions: Vec::new(),
            };
            // Each legal provider publishes roughly 2 MiB of unused labels.
            // Retaining all four sidecars in navigation would exceed 8 MiB,
            // although only four tiny memberships are actually displayed.
            runtime
                .roots
                .lock()
                .unwrap()
                .publish(
                    owner.clone(),
                    crikey_app::RootSource::Catalog(crikey_app::DeclaredCommandSource {
                        instance: 1,
                        generation: Generation::ZERO,
                        producer: 7,
                        publication: 1,
                    }),
                    &[item.clone()],
                    ResultPresentation {
                        sections: (0..128)
                            .map(|index| Section {
                                id: SectionId(format!("section-{index}")),
                                label: if index == 0 {
                                    "Useful group".into()
                                } else {
                                    "s".repeat(8192)
                                },
                            })
                            .collect(),
                        scopes: (0..128)
                            .map(|index| Scope {
                                id: ScopeId(format!("scope-{index}")),
                                label: "q".repeat(8192),
                            })
                            .collect(),
                        items: vec![ItemPresentation {
                            target: OwnedItem {
                                owner: owner.clone(),
                                item: item.stable_id.clone(),
                            },
                            section: Some(SectionId("section-0".into())),
                            scopes: Vec::new(),
                            image: None,
                        }],
                        ..Default::default()
                    },
                )
                .unwrap();
            CatalogBuild {
                plugin: owner.clone(),
                instance: 1,
                generation: Generation::ZERO,
                items: vec![item],
                persist: false,
            }
            .publish(&mut search)
            .unwrap();
        }
        let mut model = LauncherViewModel::new();
        model.activate();
        model.apply(crikey_ui::UiCommand::SetQuery("needle".into()));
        let generation = search.submit_query("needle").unwrap();
        model.begin_generation(generation);
        let mut retained = RetainedRows::default();
        retained.set_builtin(generation, search.result_rows());
        publish_projected_rows(&search, &retained, &mut model, generation);
        let before = model.frame().unwrap();
        assert_eq!(before.rows.len(), 4);
        assert!(before
            .rows
            .iter()
            .all(|row| matches!(&row.source.as_ref().unwrap().kind,
            crikey_ui::ResultSourceKind::Publication(publication)
                if publication.section.as_ref().unwrap().label == "Useful group"
                    && publication.scopes.is_empty())));
        assert_eq!(before.navigation.section_headers.len(), 4);
        model.apply(crikey_ui::UiCommand::OpenSettings);
        let settings = model.frame().unwrap();
        assert!(
            settings.settings_open,
            "unused provider metadata must not deny built-in Settings"
        );
        assert!(settings.navigation.unavailable.is_none());
        model.apply(crikey_ui::UiCommand::Back);
        let restored = model.frame().unwrap();
        assert!(!restored.settings_open);
        assert_eq!(restored.query, "needle");
        assert_eq!(model.view().unwrap().1, crikey_ui::ViewKind::RootList);
        let generation = search.submit_query("needle").unwrap();
        model.begin_generation(generation);
        retained.set_builtin(generation, search.result_rows());
        publish_projected_rows(&search, &retained, &mut model, generation);
        assert_eq!(model.frame().unwrap().navigation.section_headers.len(), 4);
    }

    #[test]
    fn absent_runtime_census_allows_exact_fallback_invocation_and_failure_still_blocks() {
        use crikey_app::{CatalogBuildResult, OrdinaryProviderState};
        use crikey_core::CommandRef;
        fn commands_executable() -> std::path::PathBuf {
            let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .parent()
                .unwrap();
            // The workspace test runner holds its own target's Cargo lock.
            let target = workspace.join("target/cli-sdk-commands");
            let output = std::process::Command::new("cargo")
                .current_dir(workspace)
                .args([
                    "build",
                    "--locked",
                    "--jobs",
                    "1",
                    "-p",
                    "crikey-plugin-sdk",
                    "--example",
                    "commands",
                    "--target-dir",
                ])
                .arg(&target)
                .output()
                .expect("SDK commands fixture build");
            assert!(
                output.status.success(),
                "SDK commands fixture build failed:\n{}",
                String::from_utf8_lossy(&output.stderr),
            );
            target
                .join("debug/examples")
                .join(format!("commands{}", std::env::consts::EXE_SUFFIX))
        }
        fn wait_for<T>(mut ready: impl FnMut() -> Option<T>) -> T {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(value) = ready() {
                    return value;
                }
                assert!(Instant::now() < deadline, "fallback worker did not settle");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        for native_only in [true, false] {
            let root = std::env::temp_dir().join(format!(
                "crikey-empty-provider-census-{}-{}",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
            ));
            let fixture = Fixture(root);
            let package = fixture.0.join("plugins/fallback");
            std::fs::create_dir_all(&package).unwrap();
            if native_only {
                let executable = commands_executable();
                let executable = executable
                    .to_string_lossy()
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"");
                std::fs::write(package.join("crikey.toml"), format!(
                    "manifest-version = 1\n[plugin]\nid = \"fallback\"\nname = \"Fallback\"\nversion = \"1.0.0\"\nruntime = \"native\"\nentrypoint = \"{executable}\"\n"
                )).unwrap();
                std::fs::write(package.join("command-ui-mode"), "integration").unwrap();
            } else {
                std::fs::write(package.join("crikey.toml"),
                    "manifest-version = 1\n[plugin]\nid = \"fallback\"\nname = \"Fallback\"\nversion = \"1.0.0\"\nruntime = \"python\"\nentrypoint = \"fallback:Fallback\"\n[python]\nrequires-python = \">=3.12\"\n[performance]\nstartup = \"lazy\"\n").unwrap();
                std::fs::write(
                    package.join("fallback.py"),
                    r#"
from pathlib import Path
from crikey_sdk import Command, Item, Plugin
class Fallback(Plugin):
    def build_catalog(self):
        return [Item("required", "Fallback", target="required", argument_policy="required")]
    def commands(self):
        return [Command("required", "Fallback", "required", argument_policy="required")]
    def suggest(self, query, context):
        if query.text == "command-ui-fail":
            raise RuntimeError("applicable suggestion failure")
    def execute(self, item, action_id, argument):
        Path(__file__).with_name("executed").write_text(argument, encoding="utf-8")
"#,
                )
                .unwrap();
            }
            let mut modern_pipeline = QueryPipeline::new(PipelineConfig::default());
            let mut modern_provider = ModernProvider::load(
                &mut modern_pipeline,
                &[fixture.0.join("plugins")],
                None,
                fixture.0.join("cache"),
                &DisabledPlugins::default(),
            );
            let mut native_pipeline = QueryPipeline::new(PipelineConfig::default());
            let mut native_provider = NativeProvider::load(
                &mut native_pipeline,
                &[fixture.0.join("plugins")],
                &DisabledPlugins::default(),
            );
            assert_eq!(
                native_provider.plugins().len(),
                usize::from(native_only),
                "{:?}",
                native_provider.unavailable()
            );
            assert_eq!(
                modern_provider.plugins().len(),
                usize::from(!native_only),
                "{:?}",
                modern_provider.unavailable()
            );
            let owner = if native_only {
                native_provider.plugins()[0].clone()
            } else {
                modern_provider.plugins()[0].clone()
            };
            if native_only {
                native_provider
                    .request_catalog_build(&owner, 1, Generation::ZERO)
                    .unwrap();
            } else {
                modern_provider
                    .request_catalog_build(&owner, 1, Generation::ZERO)
                    .unwrap();
            }
            let build = wait_for(|| {
                if native_only {
                    native_provider.take_catalog_results().into_iter().next()
                } else {
                    modern_provider.take_catalog_results().into_iter().next()
                }
            });
            let CatalogBuildResult::Complete(build) = build else {
                panic!("fallback catalog failed");
            };
            let mut search = SearchService::new(App::new());
            for stage in [
                StartupStage::WindowAndHotkey,
                StartupStage::PersistedCatalog,
                StartupStage::AcceptQueries,
            ] {
                search.complete_stage(stage).unwrap();
            }
            build.publish(&mut search).unwrap();
            if native_only {
                search
                    .intake_native_commands(&native_provider.command_snapshot(&owner).unwrap())
                    .unwrap();
            } else {
                search
                    .intake_modern_commands(&modern_provider.command_snapshot())
                    .unwrap();
            }
            let reference = CommandRef {
                provider_id: owner.clone(),
                command_id: "required".into(),
            };
            assert!(search.command_snapshot().commands.contains_key(&reference));
            let mut preferences = (*search.command_preferences_snapshot()).clone();
            preferences.revision += 1;
            preferences.preferences.fallbacks = vec![reference.clone()];
            search.publish_command_preferences(Arc::new(preferences));
            let modern = ModernDriver::spawn(modern_provider, modern_pipeline, |_: &ViewModel| {});
            let native = NativeDriver::spawn(native_provider, native_pipeline, Box::new(|_: &ViewModel| {}));
            let executor = if native_only {
                native.action_executor()
            } else {
                modern.action_executor()
            };
            let mut router = PluginActionRouter::default();
            router
                .register_with_permissions(
                    if native_only {
                        native.permissions()
                    } else {
                        modern.permissions()
                    },
                    executor.clone(),
                )
                .unwrap();
            search.set_plugin_action_router(Arc::new(router));
            let mut model = LauncherViewModel::new();
            model.activate();
            // The real applicable runtime first fails, then returns terminal
            // Empty. Only the absent runtime has an explicit empty census.
            let literal = "  'literal'; $(not-a-shell) & trailing  ";
            for query in ["command-ui-fail", literal] {
                model.apply(crikey_ui::UiCommand::SetQuery(query.into()));
                let generation = search.submit_query(query).unwrap();
                assert_eq!(search.last_query_stats().matches_found, 0);
                model.begin_generation(generation);
                let view = model.view().unwrap().0;
                let pending = submit_root_providers(
                    &modern,
                    &native,
                    ProviderQueryContext {
                        generation,
                        text: query,
                        now: 1,
                        selected: 0,
                    },
                    None,
                );
                assert_eq!(pending, (!native_only, native_only));
                let evidence = wait_for(|| {
                    let modern = modern.ordinary_search_summary(view.get())?;
                    let native = native.ordinary_search_summary(view.get())?;
                    let evidence = vec![Some(modern), Some(native)];
                    let settled = evidence.iter().flatten().all(|summary| {
                        summary.generation == generation
                            && summary
                                .providers
                                .iter()
                                .all(|provider| provider.state != OrdinaryProviderState::Pending)
                    });
                    settled.then_some(evidence)
                });
                let absent = evidence[usize::from(!native_only)].as_ref().unwrap();
                assert!(absent.providers.is_empty());
                let applicable = evidence[usize::from(native_only)].as_ref().unwrap();
                assert_eq!(applicable.providers.len(), 1);
                assert_eq!(
                    applicable.providers[0].state,
                    if query == literal {
                        OrdinaryProviderState::Empty
                    } else {
                        OrdinaryProviderState::Failed
                    }
                );
                let fallback =
                    compose_fallback_search(query, view, generation, OrdinaryProviderState::Empty, &evidence)
                        .unwrap();
                let mut retained = RetainedRows::default();
                publish_root_rows(
                    &search,
                    None,
                    &mut retained,
                    &mut model,
                    generation,
                    query,
                    Some(&fallback),
                );
                if query != literal {
                    assert!(model.frame().unwrap().rows.is_empty());
                    continue;
                }
                let Some(UiEffect::InvokeCommand {
                    reference: selected,
                    argument,
                    registry_revision,
                    ..
                }) = model.apply(crikey_ui::UiCommand::ExecuteDefault)
                else {
                    panic!("visible fallback invocation");
                };
                assert_eq!(selected, reference);
                let crikey_app::CommandSubmission::Action { receipt, .. } = search
                    .invoke_command(&selected, argument.as_deref(), registry_revision)
                    .unwrap()
                else {
                    panic!("provider fallback action");
                };
                let crikey_app::ActionSubmission::Pending(request_id) = receipt.submission else {
                    panic!("provider fallback must produce an asynchronous receipt");
                };
                let completion = wait_for(|| executor.poll_plugin_actions().into_iter().next());
                assert_eq!(completion.request_id, request_id);
                assert!(completion.outcome.is_ok(), "{:?}", completion.outcome);
                if native_only {
                    let executed =
                        std::fs::read_to_string(package.join("command-ui-executions.log")).unwrap();
                    assert!(executed.contains(&format!("argument={:?}", Some(literal))));
                    assert_eq!(executed.lines().count(), 1);
                } else {
                    assert_eq!(
                        std::fs::read_to_string(package.join("executed")).unwrap(),
                        literal
                    );
                }
            }
        }
    }

    #[test]
    fn fallback_requires_current_terminal_empty_evidence_and_retains_literal_argument() {
        use crikey_app::OrdinaryProviderState;
        let mut model = LauncherViewModel::new();
        model.activate();
        let (view, _) = model.view().unwrap();
        let generation = Generation::from_raw(9);
        let literal = "  'literal'; $(not-a-shell) & trailing  ";
        for state in [
            OrdinaryProviderState::Pending,
            OrdinaryProviderState::Failed,
            OrdinaryProviderState::Cancelled,
            OrdinaryProviderState::Matches,
            OrdinaryProviderState::Empty,
        ] {
            let summary = crikey_app::OrdinarySearchSummary {
                view: view.get(),
                generation,
                providers: vec![crikey_app::OrdinarySearchProvider {
                    plugin: PluginId("native.owner".into()),
                    state,
                }],
            };
            let search = compose_fallback_search(
                literal,
                view,
                generation,
                OrdinaryProviderState::Empty,
                &[Some(summary)],
            )
            .unwrap();
            assert_eq!(
                search.argument(),
                (state == OrdinaryProviderState::Empty).then_some(literal)
            );
        }
        let stale = crikey_app::OrdinarySearchSummary {
            view: view.get(),
            generation: Generation::from_raw(8),
            providers: vec![crikey_app::OrdinarySearchProvider {
                plugin: PluginId("native.owner".into()),
                state: OrdinaryProviderState::Empty,
            }],
        };
        assert!(!compose_fallback_search(
            literal,
            view,
            generation,
            OrdinaryProviderState::Empty,
            &[Some(stale)]
        )
        .unwrap()
        .eligible());
        assert!(
            !compose_fallback_search(literal, view, generation, OrdinaryProviderState::Empty, &[None])
                .unwrap()
                .eligible()
        );
    }

    #[test]
    fn accepted_legacy_catalog_retires_fallback_until_fresh_root_search() {
        use crikey_app::{
            CatalogBuild, DeclaredCommandSource, ModernCommandSnapshot, ModernCommandStatus,
            ModernOwnerCommands, OrdinaryProviderState, PluginActionExecutor, PluginActionReceipt,
        };
        use crikey_core::{
            ArgumentPolicy, Category, CommandAvailability, CommandDeclaration, CommandRef, ExecutableTarget,
            HitPolicy,
        };
        use std::collections::BTreeMap;
        use std::sync::Mutex;

        #[derive(Default)]
        struct FallbackRuntime(Mutex<Vec<String>>);
        impl PluginActionExecutor for FallbackRuntime {
            fn submit_plugin_action(
                &self,
                _: &PluginId,
                _: &Item,
                _: &crikey_core::ActionId,
                _: Option<&str>,
            ) -> crikey_core::Result<crikey_app::ActionRequestId> {
                unreachable!("fallback uses canonical declared dispatch")
            }

            fn submit_declared_command_with_receipt(
                &self,
                declaration: &CommandDeclaration,
                _: &DeclaredCommandSource,
                argument: Option<&str>,
            ) -> crikey_core::Result<PluginActionReceipt> {
                let mut calls = self.0.lock().unwrap();
                calls.push(argument.unwrap().to_owned());
                Ok(PluginActionReceipt {
                    request_id: crikey_app::ActionRequestId {
                        plugin: declaration.reference.provider_id.clone(),
                        sequence: calls.len() as u64,
                    },
                    query_history_allowed: false,
                })
            }
        }

        fn settle_remote(
            remote: &mut RemoteCatalogService,
            search: &mut SearchService,
            catalog_state: &mut OrdinaryProviderState,
        ) -> (Vec<crikey_app::RemoteReport>, bool) {
            assert_eq!(remote.poll(0), 1);
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let result = apply_remote_catalog(remote, search, 0, catalog_state);
                if !result.0.is_empty() {
                    return result;
                }
                assert!(Instant::now() < deadline, "remote catalog outcome did not arrive");
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        // Exercise changed and still-empty discovery through both live ingress
        // paths, including a covered root. Neither catalog owner declares commands.
        for (matching, remote) in [(true, false), (false, false), (true, true), (false, true)] {
            for covered in [false, true] {
                let query = "lateordinary";
                let legacy = if remote {
                    crikey_app::remote_owner("late-catalog")
                } else {
                    PluginId("legacy.late-catalog".into())
                };
                let fallback_owner = PluginId("modern.fallback-owner".into());
                let reference = CommandRef {
                    provider_id: fallback_owner.clone(),
                    command_id: "fallback".into(),
                };
                let item = |owner: PluginId, label: &str, policy| Item {
                    stable_id: ItemId(label.into()),
                    plugin_id: owner,
                    category: Category::Command,
                    label: label.into(),
                    description: String::new(),
                    target: String::new(),
                    search_terms: Vec::new(),
                    icon_reference: None,
                    argument_policy: policy,
                    hit_policy: HitPolicy::Recorded,
                    score_hint: 0,
                    metadata: BTreeMap::new(),
                    actions: Vec::new(),
                };
                let mut search = SearchService::new(App::new());
                for stage in [
                    StartupStage::WindowAndHotkey,
                    StartupStage::PersistedCatalog,
                    StartupStage::AcceptQueries,
                ] {
                    search.complete_stage(stage).unwrap();
                }
                CatalogBuild {
                    plugin: fallback_owner.clone(),
                    instance: 1,
                    generation: Generation::ZERO,
                    items: vec![item(fallback_owner.clone(), "Fallback", ArgumentPolicy::Required)],
                    persist: false,
                }
                .publish(&mut search)
                .unwrap();
                search
                    .intake_modern_commands(&ModernCommandSnapshot {
                        revision: 1,
                        owners: BTreeMap::from([(
                            fallback_owner.clone(),
                            Arc::new(ModernOwnerCommands {
                                request_id: 1,
                                instance: 1,
                                generation: Generation::ZERO,
                                incarnation: 1,
                                status: ModernCommandStatus::Ready,
                                declarations: vec![CommandDeclaration {
                                    reference: reference.clone(),
                                    label: "Fallback".into(),
                                    executable_target: ExecutableTarget::Item {
                                        item_id: ItemId("Fallback".into()),
                                        action_id: None,
                                    },
                                    availability: CommandAvailability::Available,
                                    argument_policy: ArgumentPolicy::Required,
                                }],
                            }),
                        )]),
                    })
                    .unwrap();
                let mut preferences = (*search.command_preferences_snapshot()).clone();
                preferences.revision += 1;
                preferences.preferences.fallbacks = vec![reference.clone()];
                search.publish_command_preferences(Arc::new(preferences));
                let runtime = Arc::new(FallbackRuntime::default());
                let mut router = PluginActionRouter::default();
                router
                    .register([fallback_owner.clone()], runtime.clone())
                    .unwrap();
                search.set_plugin_action_router(Arc::new(router));

                let application = PluginId(APPLICATION_CATALOG_PLUGIN.into());
                let mut pipeline = QueryPipeline::new(PipelineConfig::default());
                pipeline
                    .register_plugin(application.clone(), application_provider_policy())
                    .unwrap();
                let mut retained = RetainedRows::default();
                let mut model = LauncherViewModel::new();
                model.activate();
                let Some(UiEffect::Query(raw)) = model.apply(crikey_ui::UiCommand::SetQuery(query.into()))
                else {
                    panic!("ordinary query dispatch");
                };
                let generation = search.submit_query(&raw).unwrap();
                model.begin_generation(generation);
                prepare_catalog_rows(
                    &search,
                    &mut pipeline,
                    &application,
                    &raw,
                    generation,
                    1,
                    &mut retained,
                )
                .unwrap();
                assert_eq!(search.last_query_stats().matches_found, 0);
                let mut catalog_state = OrdinaryProviderState::Empty;
                let empty = |pipeline: &QueryPipeline, view: crikey_ui::ViewId, generation| {
                    vec![
                        Some(pipeline.ordinary_search_summary(view.get())),
                        Some(crikey_app::OrdinarySearchSummary {
                            view: view.get(),
                            generation,
                            providers: Vec::new(),
                        }),
                    ]
                };
                let (view, _) = model.view().unwrap();
                let fallback = compose_fallback_search(
                    query,
                    view,
                    generation,
                    catalog_state,
                    &empty(&pipeline, view, generation),
                )
                .unwrap();
                publish_root_rows(
                    &search,
                    None,
                    &mut retained,
                    &mut model,
                    generation,
                    query,
                    Some(&fallback),
                );
                let invoke = |effect: UiEffect,
                              search: &SearchService,
                              model: &LauncherViewModel,
                              retained: &RetainedRows,
                              changed: bool| {
                    let UiEffect::InvokeCommand {
                        reference,
                        argument,
                        registry_revision,
                        view,
                        generation,
                        query: raw,
                    } = effect
                    else {
                        panic!("expected executable fallback");
                    };
                    if !root_command_is_current(model, retained, changed, view, generation, &raw, query) {
                        return false;
                    }
                    search
                        .invoke_command(&reference, argument.as_deref(), registry_revision)
                        .unwrap();
                    true
                };
                let effect = model.apply(crikey_ui::UiCommand::ExecuteDefault).unwrap();
                assert!(invoke(effect.clone(), &search, &model, &retained, false));
                assert_eq!(*runtime.0.lock().unwrap(), vec![query.to_owned()]);
                let registry_revision = search.command_snapshot().revision;
                if covered {
                    model.apply(crikey_ui::UiCommand::OpenSettings);
                }
                let covered_view = model.view();

                let arrived = item(
                    legacy.clone(),
                    if matching { query } else { "Unrelated" },
                    ArgumentPolicy::Forbidden,
                );
                let catalog_changed = if remote {
                    use sha2::{Digest, Sha256};

                    let scratch = Scratch::new("remote-fallback");
                    let manifest = scratch.path.join("index.txt");
                    let slice = scratch.path.join("catalog.slice");
                    let write_document = |instance| {
                        let bytes = crikey_catalog::encode_slice_document(&crikey_catalog::CachedSlice {
                            plugin: legacy.clone(),
                            instance,
                            generation,
                            items: vec![arrived.clone()],
                        })
                        .unwrap();
                        let digest = Sha256::digest(&bytes);
                        let digest = digest
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>();
                        std::fs::write(&slice, &bytes).unwrap();
                        std::fs::write(
                            &manifest,
                            format!(
                                "crikey-remote-catalog 1\nslice catalog.slice\nbytes {}\nsha256 {digest}\n",
                                bytes.len(),
                            ),
                        )
                        .unwrap();
                    };
                    write_document(2);
                    let path = manifest.to_string_lossy().replace('\\', "/");
                    let url = if path.starts_with('/') {
                        format!("file://{path}")
                    } else {
                        format!("file:///{path}")
                    };
                    let mut remote = RemoteCatalogService::new(
                        vec![RemoteSource::new("late-catalog", &url)],
                        Arc::new(DefaultCatalogFetcher),
                        Arc::new(crikey_package_manager::TrustStore::empty()),
                    );
                    let (reports, published) = settle_remote(&mut remote, &mut search, &mut catalog_state);
                    assert!(matches!(
                        reports.as_slice(),
                        [crikey_app::RemoteReport::Published { items: 1, .. }]
                    ));
                    assert!(published);
                    if !covered {
                        // Enter is reduced immediately after the accepted
                        // report, before any new query or row publication.
                        let enter = model.apply(crikey_ui::UiCommand::ExecuteDefault).unwrap();
                        assert!(!invoke(enter, &search, &model, &retained, published));
                        assert_eq!(runtime.0.lock().unwrap().len(), 1);
                    }
                    // A valid but stale document reaches catalog refusal, not
                    // a transport failure, and must not request another refresh.
                    write_document(1);
                    remote.request_refresh();
                    let state_before_refusal = catalog_state;
                    let (reports, refused_changed) =
                        settle_remote(&mut remote, &mut search, &mut catalog_state);
                    assert!(matches!(
                        reports.as_slice(),
                        [crikey_app::RemoteReport::Refused { .. }]
                    ));
                    assert!(!refused_changed);
                    assert_eq!(catalog_state, state_before_refusal);
                    published
                } else {
                    accept_catalog_build(
                        &mut search,
                        CatalogBuild {
                            plugin: legacy.clone(),
                            instance: 2,
                            generation,
                            items: vec![arrived],
                            persist: false,
                        },
                        &mut catalog_state,
                    )
                    .unwrap();
                    true
                };
                assert_eq!(search.command_snapshot().revision, registry_revision);
                assert_eq!(catalog_state, OrdinaryProviderState::Pending);
                assert!(!invoke(
                    effect.clone(),
                    &search,
                    &model,
                    &retained,
                    catalog_changed
                ));
                if !covered {
                    // Production drains the accepted remote report before
                    // reducing the native Enter delivered in this same turn.
                    let same_turn_enter = model.apply(crikey_ui::UiCommand::ExecuteDefault).unwrap();
                    assert!(!invoke(
                        same_turn_enter,
                        &search,
                        &model,
                        &retained,
                        catalog_changed,
                    ));
                }
                assert_eq!(runtime.0.lock().unwrap().len(), 1);
                assert!(!compose_fallback_search(
                    query,
                    view,
                    generation,
                    catalog_state,
                    &empty(&pipeline, view, generation),
                )
                .unwrap()
                .eligible());

                // Refused stale publications cannot revive or overwrite evidence.
                assert!(accept_catalog_build(
                    &mut search,
                    CatalogBuild {
                        plugin: legacy.clone(),
                        instance: 1,
                        generation,
                        items: Vec::new(),
                        persist: false,
                    },
                    &mut catalog_state,
                )
                .is_err());
                assert_eq!(catalog_state, OrdinaryProviderState::Pending);
                let mut changed = catalog_changed;
                if covered {
                    assert!(take_root_input_refresh(&mut model, &mut changed).is_none());
                    assert!(changed);
                    assert_eq!(
                        model.view(),
                        covered_view,
                        "catalog refresh must not uncover root"
                    );
                    model.apply(crikey_ui::UiCommand::CloseSettings);
                }
                let refresh = take_root_input_refresh(&mut model, &mut changed).unwrap();
                assert_eq!(refresh, query);
                assert!(!changed);
                let fresh = search.submit_query(&refresh).unwrap();
                assert_ne!(fresh, generation);
                model.begin_generation(fresh);
                prepare_catalog_rows(
                    &search,
                    &mut pipeline,
                    &application,
                    &refresh,
                    fresh,
                    2,
                    &mut retained,
                )
                .unwrap();
                catalog_state = if search.last_query_stats().matches_found == 0 {
                    OrdinaryProviderState::Empty
                } else {
                    OrdinaryProviderState::Matches
                };
                let (fresh_view, _) = model.view().unwrap();
                let fallback = compose_fallback_search(
                    query,
                    fresh_view,
                    fresh,
                    catalog_state,
                    &empty(&pipeline, fresh_view, fresh),
                )
                .unwrap();
                publish_root_rows(
                    &search,
                    None,
                    &mut retained,
                    &mut model,
                    fresh,
                    query,
                    Some(&fallback),
                );
                assert!(!invoke(effect, &search, &model, &retained, false));
                let frame = model.frame().unwrap();
                model.publish(generation, vec![row("legacy.stale", "Stale")], false);
                assert!(
                    model.frame().is_none(),
                    "retired responses cannot publish a frame"
                );
                if matching {
                    assert!(frame.rows.iter().any(|row| matches!(
                        &row.target,
                        crikey_ui::ActionTarget::Result { owner, item }
                            if owner == &legacy && item == &ItemId(query.into())
                    )));
                    assert!(!frame
                        .rows
                        .iter()
                        .any(|row| { row.target == crikey_ui::ActionTarget::Command(reference.clone()) }));
                    assert_eq!(runtime.0.lock().unwrap().len(), 1);
                } else {
                    let effect = model.apply(crikey_ui::UiCommand::ExecuteDefault).unwrap();
                    assert!(invoke(effect, &search, &model, &retained, false));
                    assert_eq!(*runtime.0.lock().unwrap(), vec![query.to_owned(); 2]);
                }
            }
        }
    }

    #[test]
    fn selective_reset_pending_defers_success_publication_without_losing_exact_command() {
        let mut search = SearchService::new(App::new());
        let reference = search.command_snapshot().commands.keys().next().unwrap().clone();
        let writer = command_history::HistoryWorker::spawn(None, || {}).unwrap();
        let mut deferred = Vec::new();
        publish_learning(
            command_history::Learning::Host(reference.clone(), 42),
            &mut search,
            &writer,
            true,
            &mut deferred,
        )
        .unwrap();
        assert!(search.selection_history_snapshot().commands.is_empty());
        assert_eq!(deferred.len(), 1);
        for learning in deferred {
            learning.publish(&mut search).unwrap();
        }
        let snapshot = search.selection_history_snapshot();
        assert_eq!(snapshot.commands.len(), 1);
        assert_eq!(snapshot.commands[0].reference, reference);
        assert_eq!(snapshot.commands[0].frequency, 1);
    }

    #[test]
    fn registry_refresh_first_cli_publication_already_contains_the_selected_command() {
        let mut search = SearchService::new(App::new());
        for stage in [
            StartupStage::WindowAndHotkey,
            StartupStage::PersistedCatalog,
            StartupStage::AcceptQueries,
        ] {
            search.complete_stage(stage).unwrap();
        }
        let owner = PluginId("builtin.refresh-fixture".into());
        search
            .replace_catalog(
                &owner,
                1,
                vec![Item {
                    stable_id: ItemId("ordinary".into()),
                    plugin_id: owner.clone(),
                    category: crikey_core::Category::Command,
                    label: "Settings ordinary".into(),
                    description: String::new(),
                    target: String::new(),
                    search_terms: Vec::new(),
                    icon_reference: None,
                    argument_policy: crikey_core::ArgumentPolicy::Forbidden,
                    hit_policy: crikey_core::HitPolicy::Recorded,
                    score_hint: 0,
                    metadata: std::collections::BTreeMap::new(),
                    actions: Vec::new(),
                }],
            )
            .unwrap();
        let reference = search.command_snapshot().commands.keys().next().unwrap().clone();
        let mut model = LauncherViewModel::new();
        model.activate();
        model.apply(crikey_ui::UiCommand::SetQuery("settings".into()));
        let mut retained = RetainedRows::default();
        let first = search.submit_query("settings").unwrap();
        model.begin_generation(first);
        retained.set_calculated(first, Vec::new());
        retained.set_builtin(first, search.result_rows());
        publish_root_rows(&search, None, &mut retained, &mut model, first, "settings", None);
        model.apply(crikey_ui::UiCommand::SelectNext);
        let selected = model.frame().unwrap();
        assert_eq!(
            selected.rows[selected.selected].target,
            crikey_ui::ActionTarget::Command(reference.clone())
        );

        let query = model.refresh_root_query().unwrap();
        let refreshed = search.submit_query(&query).unwrap();
        model.begin_generation(refreshed);
        retained.set_calculated(refreshed, Vec::new());
        retained.set_builtin(refreshed, search.result_rows());
        assert!(
            retained.commands.is_empty(),
            "a new retained generation retires the old command group"
        );
        // This is the production query handler's FIRST publication, before
        // the later terminal/evidence composition pass.
        publish_root_rows(&search, None, &mut retained, &mut model, refreshed, &query, None);
        let first_refresh = model.frame().unwrap();
        assert_eq!(
            first_refresh.rows[first_refresh.selected].target,
            crikey_ui::ActionTarget::Command(reference.clone())
        );
        publish_root_rows(&search, None, &mut retained, &mut model, refreshed, &query, None);
        assert!(matches!(model.apply(crikey_ui::UiCommand::ExecuteDefault),
            Some(UiEffect::InvokeCommand { reference: invoked, generation, .. })
                if invoked == reference && generation == refreshed));
    }

    #[test]
    fn saved_effective_result_limit_reprojects_aliases_before_live_global_cap() {
        use crikey_platform::{DirectoryConvention, DirectoryEnvironment};
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "crikey-live-command-cap-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )));
        std::fs::create_dir_all(&scratch.0).unwrap();
        std::fs::write(scratch.0.join("config.toml"), "[launcher]\nmax-results = 6\n").unwrap();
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
        .fold(DirectoryEnvironment::new(), |environment, key| {
            environment.set(key, scratch.0.as_os_str())
        });
        let directories = StandardDirectories::resolve(DirectoryConvention::current(), &environment).unwrap();
        let store = ConfigStore::load_with_policy(&directories, None).unwrap();
        let mut configuration = LauncherConfiguration::from_store(store);
        let mut search = SearchService::new(App::new());
        for stage in [
            StartupStage::WindowAndHotkey,
            StartupStage::PersistedCatalog,
            StartupStage::AcceptQueries,
        ] {
            search.complete_stage(stage).unwrap();
        }
        let reference = search.command_snapshot().commands.keys().next().unwrap().clone();
        let mut preferences = search.command_preferences_snapshot();
        Arc::make_mut(&mut preferences).preferences.records.push(
            crikey_config::command_preferences::CommandPreference {
                reference: reference.clone(),
                hidden: false,
                alias: Some("cap-alias".into()),
                hotkey: None,
            },
        );
        search.publish_command_preferences(preferences);
        let mut model = LauncherViewModel::new();
        model.activate();
        model.apply(crikey_ui::UiCommand::SetQuery("cap-alias".into()));
        let generation = search.submit_query("cap-alias").unwrap();
        model.begin_generation(generation);
        let mut retained = RetainedRows::default();
        retained.configure(&configuration.store);
        retained.set_builtin(
            generation,
            (0..6)
                .map(|index| row("ordinary", &format!("row-{index}")))
                .collect(),
        );
        publish_root_rows(
            &search,
            Some(&configuration.store),
            &mut retained,
            &mut model,
            generation,
            "cap-alias",
            None,
        );
        assert_eq!(model.frame().unwrap().rows.len(), 6);

        settings::persist(&mut configuration.store, KEY_MAX_RESULTS, "1").unwrap();
        configuration.reloaded = true;
        assert!(configuration.take_reloaded());
        assert!(
            retained.configure(&configuration.store),
            "authoritative reload owes a new projection"
        );
        publish_root_rows(
            &search,
            Some(&configuration.store),
            &mut retained,
            &mut model,
            generation,
            "cap-alias",
            None,
        );
        let capped = model.frame().unwrap();
        assert_eq!(capped.rows.len(), 1);
        assert_eq!(
            capped.rows[0].target,
            crikey_ui::ActionTarget::Command(reference.clone())
        );
        assert_eq!(
            ConfigStore::load_with_policy(&directories, None)
                .unwrap()
                .get(KEY_MAX_RESULTS),
            Some("1")
        );

        // Registration/presentation consume the winning layer, never the saved draft.
        configuration.store =
            ConfigStore::load_with_overrides(&directories, None, &[(KEY_MAX_RESULTS.into(), "3".into())])
                .unwrap();
        assert!(retained.configure(&configuration.store));
        publish_root_rows(
            &search,
            Some(&configuration.store),
            &mut retained,
            &mut model,
            generation,
            "cap-alias",
            None,
        );
        let shadowed = model.frame().unwrap();
        assert_eq!(shadowed.rows.len(), 3);
        assert_eq!(
            shadowed.rows[0].target,
            crikey_ui::ActionTarget::Command(reference)
        );
    }

    #[test]
    fn hidden_required_input_survives_projection_refresh_and_cap_until_user_replaces_it() {
        #[derive(Default)]
        struct RequiredRuntime(std::sync::Mutex<Vec<(crikey_core::CommandRef, String)>>);
        impl crikey_app::PluginActionExecutor for RequiredRuntime {
            fn submit_plugin_action(
                &self,
                _: &PluginId,
                _: &Item,
                _: &crikey_core::ActionId,
                _: Option<&str>,
            ) -> crikey_core::Result<crikey_app::ActionRequestId> {
                unreachable!("Required command input uses canonical declared dispatch")
            }
            fn submit_declared_command_with_receipt(
                &self,
                declaration: &crikey_core::CommandDeclaration,
                _: &crikey_app::DeclaredCommandSource,
                argument: Option<&str>,
            ) -> crikey_core::Result<crikey_app::PluginActionReceipt> {
                let mut calls = self.0.lock().unwrap();
                calls.push((declaration.reference.clone(), argument.unwrap().to_owned()));
                Ok(crikey_app::PluginActionReceipt {
                    request_id: crikey_app::ActionRequestId {
                        plugin: declaration.reference.provider_id.clone(),
                        sequence: calls.len() as u64,
                    },
                    query_history_allowed: false,
                })
            }
        }
        let required = Arc::new(RequiredRuntime::default());
        let runtime = Arc::new(PageRuntime::default());
        let mut search = page_service(&runtime);
        for stage in [
            StartupStage::WindowAndHotkey,
            StartupStage::PersistedCatalog,
            StartupStage::AcceptQueries,
        ] {
            search.complete_stage(stage).unwrap();
        }
        let owner = PluginId("test.required-input".into());
        let item = Item {
            stable_id: ItemId("required".into()),
            plugin_id: owner.clone(),
            category: crikey_core::Category::Command,
            label: "Required input".into(),
            description: String::new(),
            target: String::new(),
            search_terms: Vec::new(),
            icon_reference: None,
            argument_policy: crikey_core::ArgumentPolicy::Required,
            hit_policy: crikey_core::HitPolicy::Recorded,
            score_hint: 0,
            metadata: std::collections::BTreeMap::new(),
            actions: Vec::new(),
        };
        let reference = crikey_core::CommandRef {
            provider_id: owner.clone(),
            command_id: "required".into(),
        };
        let mut router = PluginActionRouter::default();
        router
            .register_with_permissions(
                [(
                    PluginId("test.page".into()),
                    crikey_plugin_model::Permissions::legacy_compatibility_baseline(),
                )],
                runtime.clone(),
            )
            .unwrap();
        router
            .register_with_permissions(
                [(
                    owner.clone(),
                    crikey_plugin_model::Permissions::legacy_compatibility_baseline(),
                )],
                required.clone(),
            )
            .unwrap();
        search.set_plugin_action_router(Arc::new(router));
        let source_generation = Generation::from_raw(1);
        search.replace_catalog(&owner, 1, vec![item.clone()]).unwrap();
        search
            .accept_command_catalog(&owner, 1, source_generation)
            .unwrap();
        search
            .intake_modern_commands(&crikey_app::ModernCommandSnapshot {
                revision: 1,
                owners: std::collections::BTreeMap::from([(
                    owner.clone(),
                    Arc::new(crikey_app::ModernOwnerCommands {
                        request_id: 1,
                        instance: 1,
                        generation: source_generation,
                        incarnation: 1,
                        status: crikey_app::ModernCommandStatus::Ready,
                        declarations: vec![crikey_core::CommandDeclaration {
                            reference: reference.clone(),
                            label: item.label.clone(),
                            executable_target: crikey_core::ExecutableTarget::Item {
                                item_id: item.stable_id.clone(),
                                action_id: None,
                            },
                            availability: crikey_core::CommandAvailability::Available,
                            argument_policy: crikey_core::ArgumentPolicy::Required,
                        }],
                    }),
                )]),
            })
            .unwrap();
        let mut preferences = search.command_preferences_snapshot();
        Arc::make_mut(&mut preferences).preferences.records.push(
            crikey_config::command_preferences::CommandPreference {
                reference: reference.clone(),
                hidden: true,
                alias: None,
                hotkey: None,
            },
        );
        search.publish_command_preferences(preferences);
        let mut web = web_page_runtime();
        let mut model = LauncherViewModel::new();
        model.activate();
        // Another provider's discovery scope is retained across shortcut
        // activation. It must not filter this explicitly requested B target.
        let discovery_owner = PluginId("test.page".into());
        let discovery_item = Item {
            stable_id: ItemId("discovery".into()),
            plugin_id: discovery_owner.clone(),
            argument_policy: crikey_core::ArgumentPolicy::Forbidden,
            ..item.clone()
        };
        runtime
            .roots
            .lock()
            .unwrap()
            .publish(
                discovery_owner.clone(),
                crikey_app::RootSource::Suggestion {
                    generation: source_generation,
                    producer: 9,
                },
                &[discovery_item.clone()],
                crikey_core::result_presentation::ResultPresentation {
                    scopes: vec![crikey_core::result_presentation::Scope {
                        id: crikey_core::result_presentation::ScopeId("only-a".into()),
                        label: "Only provider A".into(),
                    }],
                    items: vec![crikey_core::result_presentation::ItemPresentation {
                        target: crikey_core::structured_arguments::OwnedItem {
                            owner: discovery_owner,
                            item: discovery_item.stable_id,
                        },
                        section: None,
                        scopes: vec![crikey_core::result_presentation::ScopeId("only-a".into())],
                        image: None,
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
        let scope = search.root_scope_choices().into_iter().next().unwrap();
        let mut restoration = model.navigation_restoration();
        restoration.scope = Some(scope.identity.clone());
        model.restore_navigation_state(restoration);
        let mut retained = RetainedRows {
            max_results: Some(0),
            ..RetainedRows::default()
        };
        let application_owner = PluginId(APPLICATION_CATALOG_PLUGIN.into());
        let mut catalog_pipeline = QueryPipeline::new(PipelineConfig::default());
        catalog_pipeline
            .register_plugin(application_owner.clone(), application_provider_policy())
            .unwrap();
        let (_, initial_catalog) = admit_root_query(
            &mut search,
            &mut catalog_pipeline,
            &application_owner,
            &mut model,
            &mut retained,
            "prior root",
            0,
        )
        .unwrap();
        initial_catalog.expect("ordinary catalog admission before dismissal");
        let appearance = crikey_ui::appearance::ResolvedAppearance::default();
        for hidden in [false, true] {
            for settings in [false, true] {
                let mut model = LauncherViewModel::new();
                model.activate();
                model.set_resume_delay(Duration::from_secs(60));
                model.restore_navigation_state(crikey_ui::NavigationRestoration {
                    scope: Some(scope.identity.clone()),
                    ..Default::default()
                });
                for page_id in ["first", "second"] {
                    open_plugin_page(
                        &mut search,
                        &mut model,
                        &mut web,
                        &PluginId("test.page".into()),
                        page_id,
                        (800, 600),
                        &appearance,
                    )
                    .unwrap();
                }
                if settings {
                    assert_eq!(
                        model.apply(crikey_ui::UiCommand::OpenSettings),
                        Some(UiEffect::ClosePage)
                    );
                    search.close_page();
                }
                if hidden {
                    model.dismiss();
                }
                assert_eq!(
                    open_shortcut_input(
                        &mut search,
                        &mut model,
                        &mut web,
                        &mut retained,
                        &reference,
                        !hidden
                    ),
                    Some(item.label.clone())
                );
                assert_eq!(model.view().unwrap().1, crikey_ui::ViewKind::RootList);
                assert!(model.take_page_reopen().is_none());
                assert!(search.page_owner().is_none());
                let frame = model.frame().unwrap();
                assert_eq!(frame.query, item.label);
                assert!(frame.navigation.can_go_back);
                assert!(
                    frame.navigation.selected_scope.is_none(),
                    "Settings/page scope must not be carried into root command input"
                );
            }
        }
        // Receipt order: Launcher toggle, then Required B, before the queued
        // native Dismiss can reach the model. request_toggle claims Hidden
        // synchronously; the model is deliberately still visible here.
        {
            let mut model = LauncherViewModel::new();
            model.activate();
            model.set_resume_delay(Duration::ZERO);
            model.restore_navigation_state(crikey_ui::NavigationRestoration {
                query: "stale discovery".into(),
                scope: Some(scope.identity.clone()),
                ..Default::default()
            });
            assert!(model.open_root_input(crikey_ui::RootInputScope::PreserveIfRoot));
            model.apply(crikey_ui::UiCommand::SetQuery("stale editor".into()));
            assert!(model.is_visible());
            assert!(model.frame().unwrap().navigation.can_go_back);
            let native_visible_after_launcher_toggle = false;
            assert_eq!(
                open_shortcut_input(
                    &mut search,
                    &mut model,
                    &mut web,
                    &mut retained,
                    &reference,
                    native_visible_after_launcher_toggle,
                ),
                Some(item.label.clone())
            );
            let frame = model.frame().unwrap();
            assert!(
                frame.navigation.selected_scope.is_none(),
                "resume-disabled hide boundary must not preserve stale A"
            );
            assert!(
                !frame.navigation.can_go_back,
                "same-drain activation must not cover the superseded visible entry"
            );
            assert_eq!(frame.query, item.label);
            let editor_view = model.view();
            // The later activation supersedes the queued Toggle, and the host
            // has already prepared the new editor; do not reset it again.
            let mut prepared_activation = true;
            finish_launcher_activation(&mut search, &mut model, &mut web, &mut prepared_activation);
            assert!(!prepared_activation);
            assert_eq!(model.view(), editor_view);
            assert_eq!(model.navigation_restoration().query, item.label);
            assert!(model.selected_scope().is_none());
        }
        // Replace from a root is legal and has no parent for Back to pop.
        // Exercise the actual Required shortcut handler both visible and resumed.
        for hidden in [false, true] {
            use crikey_core::structured_view::*;
            let mut replaced = LauncherViewModel::new();
            replaced.set_resume_delay(Duration::from_secs(60));
            replaced.activate();
            let request = replaced
                .open_standard_route(
                    PluginId("test.page".into()),
                    7,
                    StructuredRouteOutcome::Replace(RouteId("replaced-root".into())),
                )
                .unwrap();
            let original = ViewExecutionContext {
                route: request.route,
                session: request.session,
                revision: std::num::NonZeroU64::new(1).unwrap(),
            };
            assert!(replaced.publish_standard_view(
                PluginId("test.page".into()),
                7,
                ViewReply {
                    context: original.clone(),
                    descriptor: Arc::new(ViewDescriptor {
                        title: "Replaced root".into(),
                        definitions: Arc::from([]),
                        view: StandardView::List(CollectionView {
                            items: Arc::from([]),
                            sections: vec![],
                            scopes: vec![],
                            initial_selection: None,
                            initial_scope: None,
                        }),
                    }),
                }
            ));
            if hidden {
                replaced.dismiss();
            }
            assert_eq!(
                open_shortcut_input(
                    &mut search,
                    &mut replaced,
                    &mut web,
                    &mut retained,
                    &reference,
                    !hidden
                ),
                Some(item.label.clone())
            );
            assert_eq!(replaced.view().unwrap().1, crikey_ui::ViewKind::RootList);
            assert!(replaced.standard_surface().is_none());
            assert!(
                replaced.inline_arguments().is_none(),
                "Required free-form is not typed"
            );
            replaced.apply(crikey_ui::UiCommand::Back);
            let Some(crikey_ui::NavigationRoute::Standard {
                owner,
                producer,
                route,
                ..
            }) = replaced.take_page_reopen()
            else {
                panic!("Back must preserve prior route");
            };
            let reopened = replaced
                .open_standard_route(owner, producer, StructuredRouteOutcome::Replace(route))
                .unwrap();
            assert_ne!(reopened.session.surface, original.session.surface);
        }
        for (case, (available, hidden)) in [(true, false), (true, true), (false, false), (false, true)]
            .into_iter()
            .enumerate()
        {
            let now = 10 + case as u64 * 4;
            if !available {
                runtime.roots.lock().unwrap().retire_suggestions();
            }
            assert_eq!(
                search
                    .root_scope_choices()
                    .iter()
                    .any(|choice| choice.identity == scope.identity),
                available
            );
            let mut model = LauncherViewModel::new();
            model.activate();
            model.set_resume_delay(if hidden {
                Duration::from_secs(60)
            } else {
                Duration::ZERO
            });
            model.apply(crikey_ui::UiCommand::SetQuery("prior root".into()));
            model.restore_navigation_state(crikey_ui::NavigationRestoration {
                query: "prior root".into(),
                scope: Some(scope.identity.clone()),
                ..Default::default()
            });
            let mut retained = RetainedRows {
                max_results: Some(0),
                ..Default::default()
            };
            let (prior, catalog) = admit_root_query(
                &mut search,
                &mut catalog_pipeline,
                &application_owner,
                &mut model,
                &mut retained,
                "prior root",
                now,
            )
            .unwrap();
            catalog.expect("root discovery generation admitted");
            publish_root_rows(
                &search,
                None,
                &mut retained,
                &mut model,
                prior,
                "prior root",
                None,
            );
            assert_eq!(model.view().unwrap().1, crikey_ui::ViewKind::RootList);
            assert_eq!(model.selected_scope(), Some(&scope.identity));
            if hidden {
                model.dismiss();
            }
            assert_eq!(
                open_shortcut_input(
                    &mut search,
                    &mut model,
                    &mut web,
                    &mut retained,
                    &reference,
                    !hidden
                ),
                Some(item.label.clone())
            );
            assert_eq!(
                model.selected_scope(),
                Some(&scope.identity),
                "Required B preserves frozen root A, even when A is no longer an admissible new choice"
            );
            let (generation, catalog) = admit_root_query(
                &mut search,
                &mut catalog_pipeline,
                &application_owner,
                &mut model,
                &mut retained,
                &item.label,
                now + 1,
            )
            .unwrap();
            assert!(generation > prior);
            catalog.expect("Required activation uses the same real catalog generation admission");
            publish_root_rows(
                &search,
                None,
                &mut retained,
                &mut model,
                generation,
                &item.label,
                None,
            );
            model.apply(crikey_ui::UiCommand::ShowActions);
            publish_root_rows(
                &search,
                None,
                &mut retained,
                &mut model,
                generation,
                &item.label,
                None,
            );
            let frame = model.frame().unwrap();
            assert_eq!(frame.rows.len(), 1);
            assert_eq!(
                frame.rows[0].target,
                crikey_ui::ActionTarget::Command(reference.clone())
            );
            assert!(frame.action_panel.is_some());
            assert_eq!(frame.navigation.selected_scope, Some(scope.identity.clone()));
            if !available {
                assert!(
                    frame.navigation.unavailable.is_some(),
                    "unavailable root A remains visibly unavailable, not All"
                );
            }
            assert_eq!(
                frame.rows[0].command_state.as_ref().unwrap().argument_policy,
                crikey_core::ArgumentPolicy::Required
            );
            let (refreshed, catalog) = admit_root_query(
                &mut search,
                &mut catalog_pipeline,
                &application_owner,
                &mut model,
                &mut retained,
                &item.label,
                now + 2,
            )
            .unwrap();
            catalog.expect("refresh after Required activation does not desynchronize intake");
            publish_root_rows(
                &search,
                None,
                &mut retained,
                &mut model,
                refreshed,
                &item.label,
                None,
            );
            let refreshed_frame = model.frame().unwrap();
            assert_eq!(refreshed_frame.rows.len(), 1);
            assert_eq!(
                refreshed_frame.rows[0].target,
                crikey_ui::ActionTarget::Command(reference.clone())
            );
            assert_eq!(model.selected_scope(), Some(&scope.identity));
            let literal = "  'literal'; $(not-a-shell) & trailing  ";
            let registry_revision = refreshed_frame.rows[0]
                .command_state
                .as_ref()
                .unwrap()
                .registry_revision;
            let effect = model
                .apply(crikey_ui::UiCommand::InvokeCommand {
                    target: crikey_ui::ActionTarget::Command(reference.clone()),
                    argument: Some(literal.into()),
                    generation: refreshed,
                    query: item.label.clone(),
                    registry_revision,
                })
                .expect("exact Required editor submits its literal argument");
            let UiEffect::InvokeCommand {
                reference: invoked,
                argument,
                registry_revision,
                view,
                generation: submitted,
                query,
            } = effect
            else {
                panic!("Required input must invoke its exact declared command");
            };
            assert_eq!(invoked, reference);
            assert_eq!(argument.as_deref(), Some(literal));
            assert_eq!(submitted, refreshed);
            assert!(root_command_is_current(
                &model,
                &retained,
                false,
                view,
                submitted,
                &query,
                &item.label
            ));
            search
                .invoke_command(&invoked, argument.as_deref(), registry_revision)
                .unwrap();
            assert_eq!(required.0.lock().unwrap().len(), case + 1);
            assert_eq!(
                required.0.lock().unwrap()[case],
                (reference.clone(), literal.to_owned())
            );
            assert_eq!(
                model.selected_scope(),
                Some(&scope.identity),
                "submission must not silently switch discovery to All"
            );

            // This receipt was admitted during the native command's drain, before
            // the user's new text was applied. It must not retain presentation authority.
            let queued_receipt_intent = 42;
            let mut current_intent = queued_receipt_intent;
            assert_eq!(
                apply_native_command(
                    &mut model,
                    &mut retained,
                    &mut current_intent,
                    crikey_ui::UiCommand::SetQuery("new user query".into())
                ),
                Some(UiEffect::Query("new user query".into()))
            );
            assert_ne!(queued_receipt_intent, current_intent);
            assert!(retained.explicit_input.is_none());
            let (next, catalog) = admit_root_query(
                &mut search,
                &mut catalog_pipeline,
                &application_owner,
                &mut model,
                &mut retained,
                "new user query",
                now + 3,
            )
            .unwrap();
            catalog.expect("next ordinary query still shares the catalog pipeline generation");
            assert!(next > refreshed);
        }
    }

    #[test]
    fn real_dynamic_scope_survives_retirement_and_reconciles_fresh_rows_until_owner_death() {
        use crikey_core::structured_arguments::{ExecutableKey, OwnedItem};
        use std::path::PathBuf;
        use std::sync::{
            atomic::{AtomicU64, Ordering},
            Mutex,
        };

        fn wait_for<T>(stage: &str, mut observe: impl FnMut() -> Option<T>) -> T {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                if let Some(value) = observe() {
                    return value;
                }
                assert!(
                    Instant::now() < deadline,
                    "native scope consumer timed out: {stage}"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        struct Package(PathBuf);
        impl Drop for Package {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                if let Some(release) = self.0.take() {
                    let _ = release.send(());
                }
            }
        }

        // The same real SDK conformance worker used by provider admission tests.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let target = root.join("target/native-conformance");
        let output = std::process::Command::new("cargo")
            .args(["build", "--bin", "crikey-conformance-plugin", "--manifest-path"])
            .arg(root.join("compatibility/native-conformance/Cargo.toml"))
            .arg("--target-dir")
            .arg(&target)
            .output()
            .expect("build native scope worker");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let executable = target
            .join("debug")
            .join(if cfg!(windows) {
                "crikey-conformance-plugin.exe"
            } else {
                "crikey-conformance-plugin"
            })
            .canonicalize()
            .unwrap();
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let package_root = Package(std::env::temp_dir().join(format!(
            "crikey-cli-scope-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        let package = package_root.0.join("typed-scope-consumer");
        std::fs::create_dir_all(&package).unwrap();
        let executable = executable
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        std::fs::write(package.join("crikey.toml"), format!(
            "manifest-version = 1\n[plugin]\nid = \"typed-scope-consumer\"\nname = \"Scope consumer\"\nversion = \"0.1.0\"\nruntime = \"native\"\nentrypoint = \"{executable}\"\n"
        )).unwrap();
        std::fs::write(package.join("conformance-mode"), "typed").unwrap();
        let mut provider_pipeline = QueryPipeline::new(PipelineConfig::default());
        let provider = NativeProvider::load(
            &mut provider_pipeline,
            &[package_root.0.clone()],
            &DisabledPlugins::default(),
        );
        assert_eq!(provider.plugins().len(), 1, "{:?}", provider.unavailable());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut held = false;
        let publication_gate = Mutex::new(move |frame: &ViewModel| {
            if frame.generation == Generation::from_raw(1) && !frame.pending_plugins && !held {
                held = true;
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(60));
            }
        });
        let driver = NativeDriver::spawn(
            provider,
            provider_pipeline,
            Box::new(move |frame| publication_gate.lock().unwrap()(frame)),
        );
        let mut release = ReleaseOnDrop(Some(release_tx));
        let executor = driver.action_executor();
        let owner = driver.plugins().into_iter().next().unwrap();
        let mut router = PluginActionRouter::default();
        router
            .register_with_permissions(driver.permissions(), executor.clone())
            .unwrap();
        let mut search = ranked_service(&[]);
        search.set_plugin_action_router(Arc::new(router));
        let application_owner = PluginId(APPLICATION_CATALOG_PLUGIN.into());
        let mut catalog_pipeline = QueryPipeline::new(PipelineConfig::default());
        catalog_pipeline
            .register_plugin(application_owner.clone(), application_provider_policy())
            .unwrap();
        let mut model = LauncherViewModel::new();
        model.activate();
        model.apply(crikey_ui::UiCommand::SetQuery("typed".into()));
        let mut retained = RetainedRows::default();
        let (first, catalog) = admit_root_query(
            &mut search,
            &mut catalog_pipeline,
            &application_owner,
            &mut model,
            &mut retained,
            "typed",
            0,
        )
        .unwrap();
        catalog.unwrap();
        driver.submit(first, "typed", 0, Vec::new(), false, 0);
        let key = ExecutableKey {
            target: OwnedItem {
                owner: owner.clone(),
                item: ItemId("typed-suggestion".into()),
            },
            action: None,
        };
        let original = wait_for("first declaration", || executor.root_binding(&key, None));
        entered_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("provider held after complete publication");
        let selected = search
            .root_scope_choices()
            .into_iter()
            .find(|choice| {
                choice.identity.owner == owner
                    && choice.identity.id.0 == "secure"
                    && matches!(
                        choice.identity.source,
                        crikey_ui::PublicationIdentity::Suggestion { .. }
                    )
            })
            .expect("suggestion-only scope");
        publish_projected_rows(&search, &retained, &mut model, first);
        let Some(UiEffect::Query(query)) =
            model.apply(crikey_ui::UiCommand::SetScope(Some(selected.identity.clone())))
        else {
            panic!("scope selection must request a new admitted query");
        };
        let scope = crikey_app::root_scope_from_identity(&selected.identity);
        let (next, catalog) = admit_root_query(
            &mut search,
            &mut catalog_pipeline,
            &application_owner,
            &mut model,
            &mut retained,
            &query,
            1,
        )
        .unwrap();
        catalog.unwrap();
        driver
            .submit_scoped(
                ProviderQueryContext {
                    generation: next,
                    text: &query,
                    now: 1,
                    selected: 0,
                },
                Vec::new(),
                false,
                Some(scope.clone()),
            )
            .unwrap();
        retained.mark_pending(next, RowSource::Native, true);
        assert!(
            executor.root_binding(&key, None).is_none(),
            "old executable admission must retire"
        );
        publish_projected_rows(&search, &retained, &mut model, next);
        let pending = model.frame().unwrap();
        assert_eq!(
            pending.navigation.selected_scope.as_ref(),
            Some(&selected.identity)
        );
        assert!(pending.navigation.unavailable.is_none());
        assert!(pending
            .navigation
            .scopes
            .iter()
            .any(|choice| choice.identity == selected.identity));
        assert!(pending.rows.is_empty());

        release.0.take().unwrap().send(()).unwrap();
        let outcome = wait_for("fresh scoped rows", || {
            driver
                .take_outcome()
                .filter(|frame| frame.generation == next && !frame.pending_plugins)
        });
        let fresh = executor
            .root_binding(&key, None)
            .expect("fresh executable admission");
        assert_ne!(fresh.source, original.source);
        retained.absorb(next, RowSource::Native, &outcome.rows, outcome.pending_plugins);
        publish_projected_rows(&search, &retained, &mut model, next);
        let current = model.frame().unwrap();
        assert_eq!(
            current.navigation.selected_scope.as_ref(),
            Some(&selected.identity)
        );
        assert!(current.navigation.unavailable.is_none());
        assert!(current
            .navigation
            .scopes
            .iter()
            .any(|choice| choice.identity == selected.identity));
        assert!(current.rows.iter().any(|row| matches!(&row.target,
            crikey_ui::ActionTarget::Result { owner: row_owner, item } if row_owner == &owner && item.0 == "typed-suggestion")));

        drop(driver);
        assert!(!executor.root_scope_current(&scope));
        publish_projected_rows(&search, &retained, &mut model, next);
        let retired = model.frame().unwrap();
        assert_eq!(
            retired.navigation.selected_scope.as_ref(),
            Some(&selected.identity)
        );
        assert!(retired
            .navigation
            .unavailable
            .as_deref()
            .is_some_and(|notice| notice.contains("Selected scope is unavailable")));
        assert!(retired.rows.is_empty());
        assert!(!retired
            .navigation
            .scopes
            .iter()
            .any(|choice| choice.identity == selected.identity));
    }

    #[test]
    fn navigation_success_learns_frozen_ordinary_typed_and_hotkey_evidence_after_presentation_is_superseded()
    {
        use crikey_core::structured_view::{
            CollectionView, RouteId, StandardView, StructuredRouteOutcome, ViewDescriptor,
            ViewExecutionContext, ViewReply, ViewSessionIdentity,
        };
        for replace in [false, true] {
            for mode in 0..5 {
                let mut search = ranked_service(&["Route command", "Replacement"]);
                search.submit_query("Route").unwrap();
                let item = application("Route command");
                let mut reference = crikey_core::command::builtin_commands().remove(0).reference;
                reference.provider_id = item.plugin_id.clone();
                reference.command_id = "open-route".into();
                let request = crikey_app::ActionRequestId {
                    plugin: item.plugin_id.clone(),
                    sequence: 1,
                };
                let mut commands = std::collections::BTreeMap::new();
                let mut ordinary = std::collections::BTreeMap::new();
                let mut typed_items = std::collections::BTreeMap::new();
                if mode == 0 {
                    ordinary.insert(
                        request.clone(),
                        search
                            .selection_learning(&item.plugin_id, &item.stable_id)
                            .unwrap(),
                    );
                } else if mode == 1 {
                    typed_items.insert(request.clone(), item.clone());
                } else {
                    commands.insert(
                        request.clone(),
                        crikey_app::CommandLearning {
                            reference: reference.clone(),
                            item: item.clone(),
                            // Typed/password and process-hotkey admissions carry no query text.
                            query: (mode == 4).then(|| {
                                search
                                    .selection_learning(&item.plugin_id, &item.stable_id)
                                    .unwrap()
                                    .query
                            }),
                        },
                    );
                }
                // The source row is gone; learning has no presentation-eligibility input.
                search.submit_query("Replacement").unwrap();
                let route = RouteId("opened".into());
                let completion = crikey_app::PluginActionCompletion {
                    request_id: request.clone(),
                    plugin: item.plugin_id.clone(),
                    item_id: item.stable_id.clone(),
                    action_id: None,
                    outcome: Ok(ActionEffect::Navigate {
                        outcome: if replace {
                            StructuredRouteOutcome::Replace(route)
                        } else {
                            StructuredRouteOutcome::Push(route)
                        },
                        producer: 7,
                    }),
                };
                let learning = take_success_learning(
                    &completion,
                    &mut commands,
                    &mut ordinary,
                    &mut typed_items,
                    || 100,
                )
                .unwrap();
                let writer = command_history::HistoryWorker::spawn(None, || {}).unwrap();
                publish_learning(learning, &mut search, &writer, false, &mut Vec::new()).unwrap();
                let snapshot = search.selection_history_snapshot();
                assert_eq!(snapshot.selections.len(), 1);
                assert_eq!(snapshot.selections[0].item, item.stable_id);
                assert_eq!(snapshot.selections[0].frequency, 1);
                assert_eq!(snapshot.commands.len(), usize::from(mode >= 2));
                if mode >= 2 {
                    assert_eq!(snapshot.commands[0].reference, reference);
                    assert_eq!(snapshot.commands[0].frequency, 1);
                }
                assert_eq!(
                    snapshot.query_affinities.len(),
                    usize::from(mode == 0 || mode == 4)
                );
                assert!(snapshot
                    .query_affinities
                    .iter()
                    .all(|affinity| affinity.query == "route"));
                // Re-draining or the separate route-open completion has no admission evidence.
                assert!(take_success_learning(
                    &completion,
                    &mut commands,
                    &mut ordinary,
                    &mut typed_items,
                    || panic!("duplicate credit")
                )
                .is_none());
                let opened = crikey_app::PluginActionCompletion {
                    request_id: crikey_app::ActionRequestId {
                        sequence: 2,
                        ..request
                    },
                    outcome: Ok(ActionEffect::View(ViewReply {
                        context: ViewExecutionContext {
                            route: RouteId("opened".into()),
                            session: ViewSessionIdentity {
                                logical_view: std::num::NonZeroU64::new(1).unwrap(),
                                surface: std::num::NonZeroU64::new(2).unwrap(),
                            },
                            revision: std::num::NonZeroU64::new(1).unwrap(),
                        },
                        descriptor: Arc::new(ViewDescriptor {
                            title: "Opened".into(),
                            definitions: Arc::from([]),
                            view: StandardView::List(CollectionView {
                                items: Arc::from([]),
                                sections: vec![],
                                scopes: vec![],
                                initial_selection: None,
                                initial_scope: None,
                            }),
                        }),
                    })),
                    ..completion
                };
                assert!(take_success_learning(
                    &opened,
                    &mut commands,
                    &mut ordinary,
                    &mut typed_items,
                    || panic!("route-open credit")
                )
                .is_none());
                assert_eq!(search.selection_history_snapshot(), snapshot);
            }
        }
    }

    #[test]
    fn failed_or_cancelled_navigation_invocations_consume_evidence_without_learning() {
        use crikey_core::structured_arguments::{SubmissionFailureCode, SubmissionOutcome};
        for outcome in [
            Err(crikey_core::CoreError::Invalid("failed".into())),
            Ok(ActionEffect::Typed(SubmissionOutcome::Failed(
                SubmissionFailureCode::Cancelled,
            ))),
            Ok(ActionEffect::Typed(SubmissionOutcome::Failed(
                SubmissionFailureCode::Failed,
            ))),
        ] {
            let item = application("Route command");
            let request = crikey_app::ActionRequestId {
                plugin: item.plugin_id.clone(),
                sequence: 1,
            };
            let completion = crikey_app::PluginActionCompletion {
                request_id: request.clone(),
                plugin: item.plugin_id.clone(),
                item_id: item.stable_id.clone(),
                action_id: None,
                outcome,
            };
            let mut commands = std::collections::BTreeMap::new();
            let mut ordinary = std::collections::BTreeMap::new();
            let mut typed_items = std::collections::BTreeMap::from([(request, item)]);
            assert!(take_success_learning(
                &completion,
                &mut commands,
                &mut ordinary,
                &mut typed_items,
                || panic!("failure advanced learning")
            )
            .is_none());
            assert!(typed_items.is_empty());
        }
    }
}

#[cfg(test)]
mod standard_refresh_coalescing_tests {
    use super::*;
    use crikey_core::structured_view::ViewRefreshReason;

    #[test]
    fn presentation_grace_uses_only_the_exact_owner_producer_and_logical_view() {
        let mut model = LauncherViewModel::new();
        model.activate();
        let root = model.view().unwrap().0;
        let owner = PluginId("views".into());
        model
            .open_standard_route(
                owner.clone(),
                11,
                crikey_core::structured_view::StructuredRouteOutcome::Push(
                    crikey_core::structured_view::RouteId("list".into()),
                ),
            )
            .unwrap();
        let view = model.view().unwrap().0;
        assert_ne!(root, view);
        let request = crikey_app::ActionRequestId {
            plugin: owner.clone(),
            sequence: 7,
        };
        for (target_owner, producer, target_view) in [
            (PluginId("other".into()), 11, view),
            (owner.clone(), 12, view),
            (owner.clone(), 11, root),
        ] {
            let pending =
                PendingViewRequests::from([(request.clone(), (target_owner, producer, target_view, 1))]);
            assert!(pending_standard_refresh(&pending, &owner, 11, view).is_none());
        }
        let pending = PendingViewRequests::from([(request.clone(), (owner.clone(), 11, view, 1))]);
        assert_eq!(
            pending_standard_refresh(&pending, &owner, 11, view),
            Some(&request)
        );
    }

    #[test]
    fn rapid_refresh_intents_keep_one_correlation_and_only_the_latest_reason() {
        let mut model = LauncherViewModel::new();
        model.activate();
        let view = model.view().unwrap().0;
        let request = crikey_app::ActionRequestId {
            plugin: PluginId("views".into()),
            sequence: 7,
        };
        let mut pending = PendingViewRequests::new();
        pending.insert(request.clone(), (request.plugin.clone(), 11, view, 1));
        let mut latest = None;
        for reason in [
            ViewRefreshReason::Query,
            ViewRefreshReason::Scope,
            ViewRefreshReason::Selection,
        ] {
            assert!(coalesce_standard_refresh(&pending, &mut latest, view, reason));
            assert!(pending.contains_key(&request));
        }
        assert_eq!(pending.len(), 1);
        assert_eq!(latest.take(), Some((view, ViewRefreshReason::Selection)));
        pending.remove(&request);
        assert!(!coalesce_standard_refresh(
            &pending,
            &mut latest,
            view,
            ViewRefreshReason::Query
        ));
        assert!(latest.is_none());
    }
}

#[cfg(test)]
mod standard_route_resume_tests {
    use super::*;
    use crikey_core::structured_arguments::*;
    use crikey_core::structured_view::*;
    use crikey_core::ItemId;
    use std::num::NonZeroU64;

    #[test]
    fn root_revalidation_does_not_retire_nonsecret_route_draft_during_fresh_open() {
        let search = SearchService::new(App::new());
        let owner = PluginId("route-resume".into());
        let target = OwnedItem {
            owner: owner.clone(),
            item: ItemId("form".into()),
        };
        let key = ExecutableKey {
            target: target.clone(),
            action: None,
        };
        let descriptor = Arc::new(ViewDescriptor {
            title: "Form".into(),
            definitions: vec![RouteItemDefinition {
                item: crikey_core::Item {
                    stable_id: target.item.clone(),
                    plugin_id: owner.clone(),
                    category: crikey_core::Category::Application,
                    label: "Form".into(),
                    description: String::new(),
                    target: "route-local".into(),
                    search_terms: vec![],
                    icon_reference: None,
                    argument_policy: crikey_core::ArgumentPolicy::Forbidden,
                    hit_policy: crikey_core::HitPolicy::Ignored,
                    score_hint: 0,
                    metadata: Default::default(),
                    actions: vec![],
                },
                actionless_policy: Some(crikey_core::ExecutionPolicy::Plugin),
                primary_action: None,
                action_sections: vec![ActionSection {
                    id: "main".into(),
                    label: "Actions".into(),
                    entries: vec![ActionMenuEntry::Action(ExecutablePresentation {
                        action: None,
                        shortcut: None,
                        destructive: false,
                        schema: Some(Arc::new(ArgumentSchema {
                            fields: vec![ArgumentField {
                                id: FieldId("username".into()),
                                label: "Username".into(),
                                required: false,
                                placeholder: None,
                                validation_message: None,
                                kind: FieldKind::Text {
                                    min_bytes: 0,
                                    max_bytes: 128,
                                    multiline: false,
                                    default: None,
                                },
                            }],
                        })),
                    })],
                }],
            }]
            .into(),
            view: StandardView::Form(FormView { submit: key }),
        });
        let mut model = LauncherViewModel::new();
        model.set_resume_delay(Duration::from_secs(60));
        model.activate();
        let request = model
            .open_standard_route(
                owner.clone(),
                7,
                StructuredRouteOutcome::Push(RouteId("form".into())),
            )
            .unwrap();
        assert!(model.publish_standard_view(
            owner.clone(),
            7,
            ViewReply {
                context: ViewExecutionContext {
                    route: request.route,
                    session: request.session,
                    revision: NonZeroU64::new(11).unwrap()
                },
                descriptor: descriptor.clone(),
            }
        ));
        let revision = model.inline_arguments().unwrap().revision;
        let values = [(
            FieldId("username".into()),
            NonSecretValue::Text("native-route-user".into()),
        )]
        .into_iter()
        .collect();
        model.apply(crikey_ui::UiCommand::SetTypedDraft {
            revision,
            draft_revision: 1,
            draft: values,
        });
        model.dismiss();
        model.activate();
        // An activation and any answer/input turns before the fresh reply must
        // not send route restoration intent through the root-result resolver.
        revalidate_root_inline_arguments(&search, &mut model);
        assert!(model.inline_arguments().is_some());
        assert!(model.frame().unwrap().navigation.inline_arguments.is_none());
        let Some(crikey_ui::NavigationRoute::Standard {
            owner: plugin,
            producer,
            route,
            ..
        }) = model.take_page_reopen()
        else {
            panic!("missing restored form")
        };
        let request = model
            .open_standard_route(plugin, producer, StructuredRouteOutcome::Replace(route))
            .unwrap();
        revalidate_root_inline_arguments(&search, &mut model);
        let input = model.inline_arguments().unwrap();
        assert!(search.root_inline_binding(input).is_none());
        assert_eq!(
            input.draft.values.get(&FieldId("username".into())),
            Some(&NonSecretValue::Text("native-route-user".into()))
        );
        assert!(model.publish_standard_view(
            owner,
            7,
            ViewReply {
                context: ViewExecutionContext {
                    route: request.route,
                    session: request.session,
                    revision: NonZeroU64::new(12).unwrap()
                },
                descriptor,
            }
        ));
        assert_ne!(model.inline_arguments().unwrap().revision, revision);
        assert_eq!(
            model
                .inline_arguments()
                .unwrap()
                .draft
                .values
                .get(&FieldId("username".into())),
            Some(&NonSecretValue::Text("native-route-user".into()))
        );
    }
}

#[cfg(test)]
mod applied_navigation_report_tests {
    use super::*;

    #[test]
    fn current_registration_recovery_clears_only_current_shortcut_diagnostics() {
        use crikey_app::{BindingOwner, BindingStatus, HotkeyFailure, HotkeyProblem, ReconcileReport};
        use crikey_ui::navigation::{CompiledNavigation, NavigationAction, NavigationStyle};
        use crikey_ui::InterfaceDiagnosticSource;
        let mut report = ReconcileReport {
            publication: 1,
            ..Default::default()
        };
        report.bindings.insert(
            BindingOwner::Launcher,
            BindingStatus {
                requested: Some("Ctrl+Alt+Y".into()),
                active: Some("Ctrl+Alt+Space".into()),
                problem: Some(HotkeyProblem::Backend(vec![HotkeyFailure {
                    accelerator: "Ctrl+Alt+Y".into(),
                    operation: "register",
                    error: "already held".into(),
                }])),
            },
        );
        let navigation =
            CompiledNavigation::compile(NavigationStyle::Default, r#"{"next":["Ctrl+Alt+Space"]}"#).unwrap();
        let mut model = LauncherViewModel::new();
        model.activate();
        model.set_interface_diagnostic(
            InterfaceDiagnosticSource::Preferences,
            Some("Invalid desired appearance; last-good appearance retained".into()),
        );
        let (applied, problems) = project_applied_navigation(&report, &navigation);
        assert!(!applied
            .bindings()
            .iter()
            .any(|binding| binding.action == NavigationAction::Next));
        assert!(problems.iter().any(|problem| problem.contains("Ctrl+Alt+Y")));
        model.set_interface_diagnostic(InterfaceDiagnosticSource::Shortcuts, Some(problems.join("; ")));
        assert!(model.frame().unwrap().navigation.unavailable.is_none());

        report.publication = 2;
        report.bindings.insert(
            BindingOwner::Launcher,
            BindingStatus {
                requested: Some("Ctrl+Alt+Space".into()),
                active: Some("Ctrl+Alt+Space".into()),
                problem: None,
            },
        );
        let (applied, problems) = project_applied_navigation(&report, &navigation);
        assert!(
            !problems.is_empty(),
            "the still-held navigation collision is independent of registration recovery"
        );
        assert!(
            !problems.iter().any(|problem| problem.contains("Ctrl+Alt+Y")),
            "a successful current report cannot retain the previous failed desired shortcut"
        );
        assert!(!applied
            .bindings()
            .iter()
            .any(|binding| binding.action == NavigationAction::Next));
        model.set_interface_diagnostic(InterfaceDiagnosticSource::Shortcuts, Some(problems.join("; ")));
        assert!(!model.interface_diagnostics()[1]
            .as_deref()
            .unwrap()
            .contains("Ctrl+Alt+Y"));

        let (applied, problems) = project_applied_navigation(&report, &CompiledNavigation::default());
        assert!(
            problems.is_empty(),
            "a recovered report and nonconflicting map have no current shortcut warning"
        );
        assert!(applied
            .bindings()
            .iter()
            .any(|binding| binding.action == NavigationAction::Next));
        model.set_interface_diagnostic(InterfaceDiagnosticSource::Shortcuts, None);
        assert!(model.interface_diagnostics()[1].is_none());
        assert_eq!(
            model.interface_diagnostics()[0].as_deref(),
            Some("Invalid desired appearance; last-good appearance retained")
        );
        let frame = model.frame().unwrap();
        assert!(frame.navigation.unavailable.is_none());
        assert!(!frame.navigation.can_go_back);
    }
}
