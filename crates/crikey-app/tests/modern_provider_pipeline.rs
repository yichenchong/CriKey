//! A loaded modern Python plugin's suggestions must traverse the app's
//! [`QueryPipeline`] off the UI thread, with every failure contained (contract
//! §8; spec 15.6, 15.7, 24.1; acceptance 31.7, 31.9, 31.10).
//!
//! This is the modern sibling of `legacy_provider_pipeline.rs`. It proves the
//! `modern_provider` is wired into the live query path — not merely reachable
//! from the `crikey dev` commands — by spawning a real child CPython
//! interpreter, running the fixture plugin's `suggest` in that separate
//! process, and showing the item it emits cross the pipeline's bounded intake
//! and come back on the presented frame under the current generation.
//!
//! # Three proofs, one live path
//!
//! * [`modern_suggestions_cross_pipeline_intake_under_current_generation`]
//!   drives the provider directly, keeping the pipeline in hand so its bounded
//!   intake can be inspected: the modern batch is admitted, merged, and
//!   presented under the current generation. A superseded (older-generation)
//!   answer is refused at the intake boundary because `drive_query` only ever
//!   delivers the current generation (acceptance 31.7).
//! * [`modern_worker_crash_is_contained_and_a_sibling_keeps_serving`] loads two
//!   plugins where one crashes its interpreter mid-callback (`os._exit`). The
//!   crash degrades that plugin to a recorded diagnostic and does NOT abort the
//!   provider: a healthy sibling still serves, and a second query still answers
//!   (acceptance 31.9, 31.10).
//! * [`modern_supervisor_publishes_off_the_ui_thread`] drives the same plugin
//!   through the live app path — the [`ModernDriver`] supervisor — and shows the
//!   merged frame arriving asynchronously, published under the generation it was
//!   submitted with rather than a newer one.
//!
//! # A missing interpreter is a failure, not a skip
//!
//! Following the M3 standing rule, a host with no supported CPython fails loudly
//! rather than skipping: the interpreter-search error is quoted so the failure
//! is diagnosable rather than a silent green run.
//!
//! # Isolation and timing
//!
//! Every `suggest` callback runs in a separate operating-system process, never
//! in the test process. The only wall-clock bounds are the worker's startup and
//! per-call budgets the provider passes in, and the bounded poll below that
//! waits for the out-of-process answer — never a `sleep` used as a
//! synchronisation primitive.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;

use crikey_app::{
    CatalogBuildResult, DisabledPlugins, ModernDriver, ModernProvider, PipelineConfig, PluginActionRouter,
    QueryPipeline,
};
use crikey_core::{
    Action, ActionId, ArgumentPolicy, Category, ExecutionPolicy, Generation, HitPolicy, Item, ItemId,
    PluginId,
};
use crikey_plugin_supervisor::BudgetKind;
use crikey_python_host::{discover_interpreter, RequiresPython, RuntimeProfile};
use crikey_ui::ViewModel;

/// A private directory removed when the test that made it ends. Mirrors M3's
/// `Scratch`: every fixture (plugin trees, offline index, env cache) is built
/// here at test time, never committed.
#[derive(Debug)]
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);

        let path = std::env::temp_dir().join(format!(
            "crikey-modern-provider-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // A crashed earlier run must never leak fixtures into this one.
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("scratch directory is creatable");

        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    fn subdir(&self, name: &str) -> PathBuf {
        let path = self.join(name);
        fs::create_dir_all(&path).expect("scratch subdirectory is creatable");
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// The host plugin id a modern package answers as, mirroring the legacy
/// provider's `legacy.<id>` namespacing discipline (spec 10.2).
fn modern_plugin(id: &str) -> PluginId {
    PluginId(format!("modern.{id}"))
}

/// Fails loudly, never skips, when this host has no supported CPython: the
/// interpreter-search error is quoted so the failure is diagnosable.
fn require_modern_interpreter() {
    if let Err(error) = discover_interpreter(&RuntimeProfile::Bundled, &RequiresPython(">=3.12".to_owned())) {
        panic!("the modern python suite requires a supported CPython on this host: {error}");
    }
}

/// Writes a discoverable modern plugin under `root`: a `<root>/<id>/crikey.toml`
/// manifest declaring the `python` runtime plus the plugin's importable module.
/// The plugin's own directory is its import-path source (contract §3), so
/// `<module>` is importable by the `<module>:<class>` entrypoint.
fn write_modern_plugin(root: &Path, id: &str, module: &str, class_name: &str, body: &str) {
    let dir = root.join(id);
    fs::create_dir_all(&dir).expect("plugin directory is creatable");

    let manifest = format!(
        "manifest-version = 1\n\
         \n\
         [plugin]\n\
         id = \"{id}\"\n\
         name = \"{id}\"\n\
         version = \"1.0.0\"\n\
         runtime = \"python\"\n\
         entrypoint = \"{module}:{class_name}\"\n\
         \n\
         [python]\n\
         requires-python = \">=3.12\"\n"
    );
    fs::write(dir.join("crikey.toml"), manifest).expect("manifest is writable");
    fs::write(dir.join(format!("{module}.py")), body).expect("plugin module is writable");
}

/// A well-behaved plugin: one deterministic suggestion echoing the query.
const HEALTHY_SOURCE: &str = "\
from crikey_sdk.plugin import Item, Plugin


class Healthy(Plugin):
    def suggest(self, query, context):
        context.emit(
            Item(stable_id=\"healthy-1\", label=\"report \" + query.text, target=\"report\")
        )
";

/// Builds one catalog item through the provider's out-of-band catalog worker.
const CATALOG_SOURCE: &str = "\
from crikey_sdk.plugin import Item, Plugin


class Catalog(Plugin):
    def build_catalog(self):
        return [Item(stable_id=\"catalog-1\", label=\"Catalog item\", target=\"target\")]
";

/// A deliberately slow plugin action. The callback sleeps in its child
/// interpreter so the endpoint's submission path must remain visibly quick.
const ACTION_SOURCE: &str = "\
import time

from crikey_sdk.plugin import Action, Item, Plugin


class ActionPlugin(Plugin):
    def suggest(self, query, context):
        context.emit(
            Item(
                stable_id=\"action-1\",
                label=\"Action\",
                target=\"target\",
                actions=[Action(action_id=\"open\", label=\"Open\", execution_policy=\"plugin\")],
            )
        )

    def execute(self, item, action_id, argument):
        time.sleep(0.2)
";

/// A plugin whose callback kills its interpreter outright (contract §31.10):
/// `os._exit` bypasses cleanup, so the child dies mid-`suggest`.
const CRASHY_SOURCE: &str = "\
import os

from crikey_sdk.plugin import Plugin


class Crashy(Plugin):
    def suggest(self, query, context):
        os._exit(1)
";

/// A plugin that announces an in-flight callback and then cooperatively waits
/// for cancellation. A newer query must interrupt it rather than wait for the
/// full modern call budget.
const CANCELLABLE_SOURCE: &str = "\
import os
import time

from crikey_sdk.plugin import Item, Plugin


class Cancellable(Plugin):
    def suggest(self, query, context):
        with open(os.path.join(os.path.dirname(__file__), \"running\"), \"w\") as marker:
            marker.write(\"1\")
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline:
            if context.cancelled:
                return
            time.sleep(0.01)
        context.emit(Item(stable_id=\"cancelled-1\", label=\"late\", target=\"late\"))
";

/// A plugin that ignores cancellation and sleeps long enough to distinguish
/// the manifest hard deadline from the provider's transport upper bound.
const TIMEOUT_SOURCE: &str = "\
import time

from crikey_sdk.plugin import Item, Plugin


class Timeout(Plugin):
    def suggest(self, query, context):
        time.sleep(3.0)
        context.emit(Item(stable_id=\"timeout-1\", label=\"late\", target=\"late\"))
";

/// True when the provider recorded an attributable crash diagnostic for
/// `plugin`, whether as a runtime dispatch failure or a degraded unavailable
/// entry (contract §8: a crash becomes a recorded diagnostic, never a panic).
fn crash_is_recorded(provider: &ModernProvider, plugin: &PluginId) -> bool {
    let dispatched = provider
        .dispatch_failures()
        .iter()
        .any(|(id, reason)| id == plugin && !reason.is_empty());
    let degraded = provider
        .unavailable()
        .iter()
        .any(|entry| entry.plugin.as_ref() == Some(plugin) && !entry.reason.is_empty());
    dispatched || degraded
}

#[test]
fn modern_suggestions_cross_pipeline_intake_under_current_generation() {
    require_modern_interpreter();

    let scratch = Scratch::new("intake");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "healthy",
        "healthy_plugin",
        "Healthy",
        HEALTHY_SOURCE,
    );

    let healthy = modern_plugin("healthy");
    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");

    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );

    // Discovery honours skip-don't-fail: the healthy fixture must have loaded and
    // registered with the pipeline (acceptance 31.9).
    assert!(
        provider.plugins().contains(&healthy),
        "the healthy modern plugin must load and register; unavailable: {:?}",
        provider.unavailable(),
    );

    // A query typed into the app dispatches to the modern plugin, whose child
    // process answers `suggest`, and the item crosses the pipeline.
    let frame = provider
        .drive_query(&mut pipeline, "report", 17)
        .expect("the admitted current modern batch produces a frame");

    // The frame belongs to the query's generation, and it is the pipeline's
    // currently visible one: a stale answer would have been refused at intake
    // rather than shown here (acceptance 31.7).
    assert_eq!(
        pipeline.visible_generation(),
        Some(frame.generation),
        "the presented frame is the current generation",
    );

    // The modern item genuinely traversed the bounded intake: admitted and
    // merged, exactly as the built-in application provider's batch is.
    assert!(
        pipeline.intake_diagnostics().admitted() >= 1,
        "the modern batch must be admitted to intake",
    );
    assert!(
        pipeline.intake_diagnostics().merged() >= 1,
        "the modern batch must be merged out of intake",
    );

    // And it is present on the frame, owned by the modern plugin.
    assert!(
        frame.rows.iter().any(|row| row.plugin_name == healthy.0),
        "the presented frame must carry the modern plugin's suggestion, found: {:?}",
        frame
            .rows
            .iter()
            .map(|row| (row.plugin_name.clone(), row.label.clone()))
            .collect::<Vec<_>>(),
    );

    provider.shutdown(180);
}

#[test]
fn modern_worker_crash_is_contained_and_a_sibling_keeps_serving() {
    require_modern_interpreter();

    let scratch = Scratch::new("crash");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "healthy",
        "healthy_plugin",
        "Healthy",
        HEALTHY_SOURCE,
    );
    write_modern_plugin(&plugins_root, "crashy", "crashy_plugin", "Crashy", CRASHY_SOURCE);

    let healthy = modern_plugin("healthy");
    let crashy = modern_plugin("crashy");
    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");

    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );

    // Both plugins load cleanly — the crash is a *runtime* fault in `suggest`,
    // not a load fault — so both are registered before any query.
    assert!(
        provider.plugins().contains(&healthy),
        "the healthy plugin must load; unavailable: {:?}",
        provider.unavailable(),
    );
    assert!(
        provider.plugins().contains(&crashy),
        "the crashing plugin must also load before it faults; unavailable: {:?}",
        provider.unavailable(),
    );

    // Driving the query runs both children. The crash of one MUST NOT abort the
    // provider: a frame is still produced for the healthy sibling.
    let frame = provider
        .drive_query(&mut pipeline, "report", 17)
        .expect("a crashing plugin must not stop the healthy sibling from producing a frame");

    assert!(
        frame.rows.iter().any(|row| row.plugin_name == healthy.0),
        "the healthy sibling must still serve despite the crash, found: {:?}",
        frame
            .rows
            .iter()
            .map(|row| (row.plugin_name.clone(), row.label.clone()))
            .collect::<Vec<_>>(),
    );
    assert!(
        !frame.rows.iter().any(|row| row.plugin_name == crashy.0),
        "the crashed plugin must contribute no rows",
    );

    // The crash is contained as an attributable diagnostic, never a panic
    // (contract §8, acceptance 31.10).
    assert!(
        crash_is_recorded(&provider, &crashy),
        "the interpreter crash must be recorded against the plugin; \
         dispatch_failures: {:?}, unavailable: {:?}",
        provider.dispatch_failures(),
        provider.unavailable(),
    );

    // A second query proves the provider (and the process) stayed alive: the
    // healthy sibling still answers after the crash.
    let again = provider
        .drive_query(&mut pipeline, "report again", 42)
        .expect("the provider keeps serving after a contained crash");
    assert!(
        again.rows.iter().any(|row| row.plugin_name == healthy.0),
        "the healthy sibling keeps serving on the next query, found: {:?}",
        again
            .rows
            .iter()
            .map(|row| (row.plugin_name.clone(), row.label.clone()))
            .collect::<Vec<_>>(),
    );

    provider.shutdown(180);
}

#[test]
fn modern_supervisor_publishes_off_the_ui_thread() {
    require_modern_interpreter();

    let scratch = Scratch::new("supervisor");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "healthy",
        "healthy_plugin",
        "Healthy",
        HEALTHY_SOURCE,
    );

    let healthy = modern_plugin("healthy");
    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");

    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );
    assert!(
        provider.plugins().contains(&healthy),
        "the healthy modern plugin must load and register; unavailable: {:?}",
        provider.unavailable(),
    );

    // The live app path drives the plugin off the UI thread. The supervisor
    // publishes each merged frame through this callback, exactly as the launcher
    // forwards it to the renderer.
    let published: Arc<Mutex<Option<ViewModel>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&published);
    let driver = ModernDriver::spawn(provider, pipeline, move |frame| {
        *sink.lock().expect("the publish sink is not poisoned") = Some(frame.clone());
    });
    assert!(
        driver.has_plugins(),
        "the supervisor must serve the loaded modern plugin",
    );

    // Submitting returns immediately: the UI thread never blocks on the child
    // interpreter (spec 6.5, acceptance 31.1). The merged frame is tagged with
    // this generation and must never surface under a newer one.
    let generation = Generation::from_raw(1);
    driver.submit(generation, "report", 17, Vec::new(), false, 0);

    // Poll for the asynchronous publish with a bounded budget: this only waits
    // for the out-of-process answer, it does not busy-block the caller.
    let mut frame = None;
    for _ in 0..2_000 {
        if let Some(candidate) = published
            .lock()
            .expect("the publish sink is not poisoned")
            .clone()
        {
            frame = Some(candidate);
            break;
        }
        sleep(Duration::from_millis(5));
    }
    let frame = frame.expect("the supervisor must publish a modern frame off the UI thread");

    assert_eq!(
        frame.generation, generation,
        "the async frame is published under the generation it was submitted with, never a newer one",
    );
    assert!(
        frame.rows.iter().any(|row| row.plugin_name == healthy.0),
        "the async frame must carry the modern plugin's suggestion, found: {:?}",
        frame
            .rows
            .iter()
            .map(|row| (row.plugin_name.clone(), row.label.clone()))
            .collect::<Vec<_>>(),
    );

    // Dropping the driver signals shutdown and joins the supervisor thread,
    // tearing the child down cleanly — no thread or process leak.
    drop(driver);
}

/// Plugin A: a distinct item so it cannot be confused with plugin B's answer.
const ALPHA_SOURCE: &str = "\
from crikey_sdk.plugin import Item, Plugin


class Provider(Plugin):
    def suggest(self, query, context):
        context.emit(Item(stable_id=\"a-1\", label=\"alpha-item\", target=\"a\"))
";

/// Plugin B: the SAME entrypoint string (`provider:Provider`) and an identical
/// empty environment as plugin A, but a different source dir and a different
/// item — so a shared worker would serve the wrong plugin's results.
const BETA_SOURCE: &str = "\
from crikey_sdk.plugin import Item, Plugin


class Provider(Plugin):
    def suggest(self, query, context):
        context.emit(Item(stable_id=\"b-1\", label=\"beta-item\", target=\"b\"))
";

/// A plugin declaring a §19.4 `minimum-query-length`, to prove the pipeline
/// schedules it under the manifest-derived policy rather than the flat default.
const GATED_SOURCE: &str = "\
from crikey_sdk.plugin import Item, Plugin


class Gated(Plugin):
    def suggest(self, query, context):
        context.emit(Item(stable_id=\"gated-1\", label=\"gated hit\", target=\"g\"))
";

#[test]
fn distinct_source_dirs_do_not_share_a_worker() {
    require_modern_interpreter();

    let scratch = Scratch::new("identity");
    let plugins_root = scratch.subdir("plugins");
    // Same entrypoint string and identical (empty) environments; only the source
    // directory differs. A `(env, entrypoint)`-only key collapses these onto one
    // worker (pinned decision 1).
    write_modern_plugin(&plugins_root, "alpha", "provider", "Provider", ALPHA_SOURCE);
    write_modern_plugin(&plugins_root, "beta", "provider", "Provider", BETA_SOURCE);

    let alpha = modern_plugin("alpha");
    let beta = modern_plugin("beta");
    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");

    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );
    assert!(
        provider.plugins().contains(&alpha) && provider.plugins().contains(&beta),
        "both plugins must load; unavailable: {:?}",
        provider.unavailable(),
    );

    let frame = provider
        .drive_query(&mut pipeline, "q", 17)
        .expect("both plugins produce a frame");

    let alpha_row = frame.rows.iter().find(|row| row.plugin_name == alpha.0);
    let beta_row = frame.rows.iter().find(|row| row.plugin_name == beta.0);
    assert!(
        alpha_row.is_some_and(|row| row.label == "alpha-item"),
        "plugin alpha must answer with its own item; rows: {:?}",
        frame
            .rows
            .iter()
            .map(|r| (r.plugin_name.clone(), r.label.clone()))
            .collect::<Vec<_>>(),
    );
    // Kills the shared-worker mutation: with a `(env, entrypoint)`-only key,
    // plugin beta is served by alpha's worker and its row reads "alpha-item".
    assert!(
        beta_row.is_some_and(|row| row.label == "beta-item"),
        "plugin beta must answer with ITS OWN worker's item, not a shared \
         worker's; rows: {:?}",
        frame
            .rows
            .iter()
            .map(|r| (r.plugin_name.clone(), r.label.clone()))
            .collect::<Vec<_>>(),
    );

    provider.shutdown(180);
}

#[test]
fn a_crashed_worker_records_one_failure_and_stays_unavailable() {
    require_modern_interpreter();

    let scratch = Scratch::new("bounded");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "healthy",
        "healthy_plugin",
        "Healthy",
        HEALTHY_SOURCE,
    );
    write_modern_plugin(&plugins_root, "crashy", "crashy_plugin", "Crashy", CRASHY_SOURCE);

    let healthy = modern_plugin("healthy");
    let crashy = modern_plugin("crashy");
    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");

    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );
    assert!(
        provider.plugins().contains(&healthy) && provider.plugins().contains(&crashy),
        "both plugins load before the crash; unavailable: {:?}",
        provider.unavailable(),
    );

    // Several queries after the crash: the healthy sibling keeps serving on each.
    for iteration in 0..5 {
        let now = 100 * (iteration as u64 + 1);
        let frame = provider.drive_query(&mut pipeline, &format!("report {iteration}"), now);
        assert!(
            frame.is_some_and(|frame| frame.rows.iter().any(|row| row.plugin_name == healthy.0)),
            "the healthy sibling keeps serving on query {iteration} despite the crash",
        );
    }

    // The crash is recorded exactly ONCE, not once per keystroke: kills the
    // "push an unbounded failure entry every query" mutation.
    let crashy_failures = provider
        .dispatch_failures()
        .iter()
        .filter(|(plugin, _)| plugin == &crashy)
        .count();
    assert_eq!(
        crashy_failures,
        1,
        "a crashed plugin's failure is recorded once, not per keystroke; failures: {:?}",
        provider.dispatch_failures(),
    );
    assert!(
        crash_is_recorded(&provider, &crashy),
        "the crashed plugin stays cleanly recorded as unavailable",
    );

    provider.shutdown(180);
}

#[test]
fn modern_plugin_is_scheduled_under_its_manifest_query_policy() {
    require_modern_interpreter();

    let scratch = Scratch::new("policy");
    let plugins_root = scratch.subdir("plugins");
    let dir = plugins_root.join("gated");
    fs::create_dir_all(&dir).expect("plugin directory is creatable");
    // A manifest declaring `[activation] minimum-query-length = 5` (§19.4). The
    // flat `PluginPolicy::modern()` default is 0, so only a manifest-derived
    // policy gates a short query.
    let manifest = "manifest-version = 1\n\
                    \n\
                    [plugin]\n\
                    id = \"gated\"\n\
                    name = \"gated\"\n\
                    version = \"1.0.0\"\n\
                    runtime = \"python\"\n\
                    entrypoint = \"gated_plugin:Gated\"\n\
                    \n\
                    [python]\n\
                    requires-python = \">=3.12\"\n\
                    \n\
                    [activation]\n\
                    minimum-query-length = 5\n";
    fs::write(dir.join("crikey.toml"), manifest).expect("manifest is writable");
    fs::write(dir.join("gated_plugin.py"), GATED_SOURCE).expect("plugin module is writable");

    let gated = modern_plugin("gated");
    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");

    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );
    assert!(
        provider.plugins().contains(&gated),
        "the plugin must load; unavailable: {:?}",
        provider.unavailable(),
    );

    // A query below the declared minimum must NOT dispatch the plugin. Under the
    // flat default (0) it would, so this assertion kills the "register the flat
    // default instead of the manifest policy" mutation.
    let short = provider.drive_query(&mut pipeline, "hi", 17);
    assert!(
        short.is_none_or(|frame| { !frame.rows.iter().any(|row| row.plugin_name == gated.0) }),
        "a query below the declared minimum-query-length must not dispatch the plugin",
    );

    // A query at or above the minimum dispatches and the plugin serves, proving
    // the no-row above was the policy gate, not a broken plugin.
    let long = provider
        .drive_query(&mut pipeline, "hello there", 5_000)
        .expect("a query above the minimum produces a frame");
    assert!(
        long.rows.iter().any(|row| row.plugin_name == gated.0),
        "a query above the declared minimum must dispatch the plugin; rows: {:?}",
        long.rows
            .iter()
            .map(|r| (r.plugin_name.clone(), r.label.clone()))
            .collect::<Vec<_>>(),
    );

    provider.shutdown(180);
}

/// The defect this closes: `drive_query` used to run `collect_suggestions`
/// over *every* loaded plugin before the pipeline had ticked, so the first
/// keystroke started the child interpreter of every `startup = "lazy"` modern
/// plugin — including ones whose own activation gate excluded that query. The
/// gate then discarded the answer it had just paid an interpreter startup for.
///
/// Proof is the marker file: the plugin module writes it at import time, so it
/// exists if and only if a child interpreter actually imported the plugin.
/// Asserting on rows alone would not distinguish "never started" from
/// "started, answered, and had its answer dropped by the gate".
///
/// The ungated sibling is load bearing twice over. It makes each keystroke
/// dispatch *something*, so the provider genuinely reaches its collection step
/// with a live request list rather than short-circuiting on an empty tick; and
/// it is what forces the collection to be filtered by the scheduler's
/// requested set, since collecting over the loaded set instead would start the
/// gated plugin alongside the sibling the query really named.
/// The gate under test is a §8.11 activation pattern, which also covers the
/// declaration end to end: manifest, validation, resolved policy, scheduler.
#[test]
fn a_gated_lazy_plugin_is_never_started_for_a_query_it_cannot_serve() {
    require_modern_interpreter();

    let scratch = Scratch::new("lazy-gate");
    let plugins_root = scratch.subdir("plugins");
    let dir = plugins_root.join("patterned");
    fs::create_dir_all(&dir).expect("plugin directory is creatable");
    let marker = dir.join("imported.marker");

    // `startup` is omitted deliberately: `lazy` is the manifest default
    // (`PerformanceSection::default`), and the test must exercise the default
    // rather than an opt-in.
    let manifest = "manifest-version = 1\n\
                    \n\
                    [plugin]\n\
                    id = \"patterned\"\n\
                    name = \"patterned\"\n\
                    version = \"1.0.0\"\n\
                    runtime = \"python\"\n\
                    entrypoint = \"patterned_plugin:Patterned\"\n\
                    \n\
                    [python]\n\
                    requires-python = \">=3.12\"\n\
                    \n\
                    [activation]\n\
                    patterns = [\"^issue [0-9]+$\"]\n";
    fs::write(dir.join("crikey.toml"), manifest).expect("manifest is writable");
    let source = format!(
        "import pathlib\n\
         from crikey_sdk.plugin import Item, Plugin\n\
         \n\
         pathlib.Path(r\"{marker}\").write_text(\"imported\")\n\
         \n\
         \n\
         class Patterned(Plugin):\n\
         \x20   def suggest(self, query, context):\n\
         \x20       context.emit(Item(stable_id=\"p-1\", label=\"patterned hit\", target=\"p\"))\n",
        marker = marker.display()
    );
    fs::write(dir.join("patterned_plugin.py"), source).expect("plugin module is writable");
    // The ungated sibling: no `[activation]` at all, so every keystroke below
    // dispatches it and the provider always has real work to collect.
    write_modern_plugin(
        &plugins_root,
        "healthy",
        "healthy_plugin",
        "Healthy",
        HEALTHY_SOURCE,
    );

    let patterned = modern_plugin("patterned");
    let healthy = modern_plugin("healthy");
    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");

    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );
    for plugin in [&patterned, &healthy] {
        assert!(
            provider.plugins().contains(plugin),
            "`{}` must load; unavailable: {:?}",
            plugin.0,
            provider.unavailable(),
        );
    }
    assert!(
        !marker.exists(),
        "a lazy plugin must own no child interpreter before any query"
    );

    // Three non-matching queries, not one: a provider that started the worker
    // on the first keystroke and reused it afterwards would still fail the
    // first assertion, but a provider that started it on any later keystroke
    // must fail too.
    for (at, query) in [(17, "issue"), (1_000, "issue abc"), (2_000, "reopen issue 42")] {
        let frame = provider
            .drive_query(&mut pipeline, query, at)
            .unwrap_or_else(|| panic!("`{query}` reaches the ungated sibling and produces a frame"));
        assert!(
            frame.rows.iter().any(|row| row.plugin_name == healthy.0),
            "`{query}` must still dispatch the ungated sibling, or the gated plugin's silence \
             proves nothing; rows: {:?}",
            frame
                .rows
                .iter()
                .map(|row| row.plugin_name.clone())
                .collect::<Vec<_>>(),
        );
        assert!(
            !frame.rows.iter().any(|row| row.plugin_name == patterned.0),
            "`{query}` does not match the declared pattern and must produce no rows for it"
        );
        assert!(
            !marker.exists(),
            "`{query}` is excluded by the plugin's own activation pattern, so no child \
             interpreter may be started to ask it — not even alongside the sibling that was asked"
        );
    }

    // A matching query proves the silence above was the gate and not a broken
    // plugin: the interpreter starts here, on demand, and serves.
    let served = provider
        .drive_query(&mut pipeline, "issue 42", 5_000)
        .expect("a query matching the declared pattern produces a frame");
    assert!(
        served.rows.iter().any(|row| row.plugin_name == patterned.0),
        "a query matching the declared pattern must dispatch the plugin; rows: {:?}",
        served
            .rows
            .iter()
            .map(|row| (row.plugin_name.clone(), row.label.clone()))
            .collect::<Vec<_>>(),
    );
    assert!(
        marker.exists(),
        "the matching query must start the child interpreter it was deferred for"
    );

    provider.shutdown(6_000);
}

#[test]
fn modern_driver_refuses_a_superseded_generation() {
    require_modern_interpreter();

    let scratch = Scratch::new("supersede");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "healthy",
        "healthy_plugin",
        "Healthy",
        HEALTHY_SOURCE,
    );

    let healthy = modern_plugin("healthy");
    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");

    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );
    assert!(
        provider.plugins().contains(&healthy),
        "the healthy plugin must load; unavailable: {:?}",
        provider.unavailable(),
    );

    // Record EVERY published frame's generation, so a superseded frame that
    // slips through is observable rather than silently overwritten.
    let published: Arc<Mutex<Vec<Generation>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&published);
    let driver = ModernDriver::spawn(provider, pipeline, move |frame| {
        sink.lock()
            .expect("the publish sink is not poisoned")
            .push(frame.generation);
    });
    assert!(
        driver.has_plugins(),
        "the supervisor must serve the loaded plugin"
    );

    // Two generations submitted back to back: the older is superseded by the
    // newer before the child interpreter can answer it.
    let older = Generation::from_raw(1);
    let newer = Generation::from_raw(2);
    driver.submit(older, "report old", 17, Vec::new(), false, 0);
    driver.submit(newer, "report new", 18, Vec::new(), false, 0);

    // Bounded poll for the newer generation's frame; only waits for the
    // out-of-process answer, never a sleep used to order events.
    let mut seen_newer = false;
    for _ in 0..2_000 {
        if published
            .lock()
            .expect("the publish sink is not poisoned")
            .contains(&newer)
        {
            seen_newer = true;
            break;
        }
        sleep(Duration::from_millis(5));
    }
    assert!(seen_newer, "the newer generation must be presented");

    // A delayed caller must also be unable to rewind the live generation after
    // the newer frame is already visible. Without a monotonic intake guard,
    // this submission queues an obsolete frame and publishes generation 1.
    driver.submit(older, "report old again", 19, Vec::new(), false, 0);
    for _ in 0..200 {
        if published
            .lock()
            .expect("the publish sink is not poisoned")
            .iter()
            .any(|generation| *generation == older)
        {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    let generations = published
        .lock()
        .expect("the publish sink is not poisoned")
        .clone();
    assert!(
        generations.iter().all(|generation| *generation == newer),
        "a delayed older submission must not rewind publication; saw {generations:?}",
    );

    drop(driver);
}

#[test]
fn modern_driver_cancels_a_superseded_in_flight_callback() {
    require_modern_interpreter();

    let scratch = Scratch::new("cancel-in-flight");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "cancellable",
        "cancellable_plugin",
        "Cancellable",
        CANCELLABLE_SOURCE,
    );

    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");
    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root.clone()],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );
    let plugin = modern_plugin("cancellable");
    assert!(
        provider.plugins().contains(&plugin),
        "the cancellable plugin must load; unavailable: {:?}",
        provider.unavailable(),
    );

    let published: Arc<Mutex<Vec<Generation>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&published);
    let driver = ModernDriver::spawn(provider, pipeline, move |frame| {
        sink.lock()
            .expect("the publish sink is not poisoned")
            .push(frame.generation);
    });

    let older = Generation::from_raw(1);
    let newer = Generation::from_raw(2);
    driver.submit(older, "old", 17, Vec::new(), false, 0);
    let running = plugins_root.join("cancellable").join("running");
    for _ in 0..2_000 {
        if running.is_file() {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    assert!(
        running.is_file(),
        "the first callback must be in flight before supersession"
    );

    let started = std::time::Instant::now();
    driver.submit(newer, "new", 18, Vec::new(), false, 0);
    let mut seen_newer = false;
    for _ in 0..2_000 {
        if published
            .lock()
            .expect("the publish sink is not poisoned")
            .contains(&newer)
        {
            seen_newer = true;
            break;
        }
        sleep(Duration::from_millis(5));
    }
    assert!(
        seen_newer,
        "the newer query must complete after cancelling the old callback (elapsed {:?})",
        started.elapsed(),
    );
    let generations = published
        .lock()
        .expect("the publish sink is not poisoned")
        .clone();
    assert!(
        generations.iter().all(|generation| *generation == newer),
        "the cancelled callback must never publish its old generation; saw {generations:?}",
    );

    drop(driver);
}

#[test]
fn modern_manifest_hard_deadline_limits_suggest_call() {
    require_modern_interpreter();

    let scratch = Scratch::new("manifest-timeout");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "timeout",
        "timeout_plugin",
        "Timeout",
        TIMEOUT_SOURCE,
    );
    let manifest_path = plugins_root.join("timeout").join("crikey.toml");
    let mut manifest = fs::read_to_string(&manifest_path).expect("manifest is readable");
    manifest.push_str("\n[performance]\nsuggest-hard-timeout-ms = 100\n");
    fs::write(&manifest_path, manifest).expect("manifest deadline is writable");

    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");
    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );
    let plugin = modern_plugin("timeout");
    assert!(
        provider.plugins().contains(&plugin),
        "the timeout plugin must load; unavailable: {:?}",
        provider.unavailable(),
    );

    let started = std::time::Instant::now();
    let frame = provider
        .drive_query(&mut pipeline, "timeout", 17)
        .expect("a timed-out plugin still yields a current empty frame");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the manifest hard deadline must stop suggest near 100 ms, not the 120 s transport cap (elapsed {:?})",
        started.elapsed(),
    );
    assert!(
        !frame.rows.iter().any(|row| row.plugin_name == plugin.0),
        "a timed-out plugin must contribute no rows",
    );

    provider.shutdown(0);
}

#[test]
fn modern_catalog_build_uses_and_releases_the_catalog_budget() {
    require_modern_interpreter();

    let scratch = Scratch::new("catalog-budget");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "catalog",
        "catalog_plugin",
        "Catalog",
        CATALOG_SOURCE,
    );

    let catalog_plugin = modern_plugin("catalog");
    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");
    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );
    assert!(
        provider.plugins().contains(&catalog_plugin),
        "the catalog plugin must load; unavailable: {:?}",
        provider.unavailable()
    );

    let request_id = provider
        .request_catalog_build(&catalog_plugin, 7, Generation::from_raw(3))
        .expect("the loaded plugin's catalog request is admitted");
    assert!(request_id > 0);

    let mut results = None;
    for _ in 0..2_000 {
        let ready = provider.take_catalog_results();
        if !ready.is_empty() {
            results = Some(ready);
            break;
        }
        sleep(Duration::from_millis(5));
    }
    let result = results
        .expect("the bounded catalog worker must produce an observable result")
        .into_iter()
        .next()
        .expect("one request produces one result");
    match result {
        CatalogBuildResult::Complete(build) => {
            assert_eq!(build.plugin, catalog_plugin);
            assert_eq!(build.instance, 7);
            assert_eq!(build.generation, Generation::from_raw(3));
            assert_eq!(build.items.len(), 1);
            assert_eq!(build.items[0].stable_id.0, "catalog-1");
        }
        other => panic!("catalog request failed unexpectedly: {other:?}"),
    }

    assert_eq!(
        pipeline
            .plugin_budget(&catalog_plugin)
            .expect("the plugin remains registered")
            .in_flight(BudgetKind::Catalog),
        0,
        "catalog completion must release the shared catalog slot"
    );
    provider.shutdown(0);
}

fn wait_for_preview_observation<T>(mut observe: impl FnMut() -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = observe() {
            return value;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "preview observation did not arrive"
        );
        sleep(Duration::from_millis(2));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn preview_send_backpressure_reaps_before_terminal_and_releases_query_and_preview() {
    exercise_preview_send_backpressure(false);
    exercise_preview_send_backpressure(true);
}

#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "Linux-only transport regression uses pidfd syscalls, non-consuming pipe ioctls and WNOWAIT to signal and inspect only owned descriptors without stealing child status"
)]
fn exercise_preview_send_backpressure(prior_configuration: bool) {
    use std::io::Write as _;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::AtomicBool;

    require_modern_interpreter();
    let scratch = Scratch::new("preview-send-deadline");
    let root = scratch.subdir("plugins");
    for id in ["blocked", "healthy"] {
        write_modern_plugin(
            &root,
            id,
            "plugin",
            "Fixture",
            r#"
import os, fcntl
from crikey_sdk import Item, Plugin, Preview
class Fixture(Plugin):
    def start(self):
        assert fcntl.fcntl(0, fcntl.F_SETPIPE_SZ, 4096) < 128 * 1024
    def suggest(self, query, context):
        context.emit(Item(stable_id="selected", label=query.text + " " + str(os.getpid()),
                          description="x" * (128 * 1024),
                          target=str(os.getpid()), preview_deferred=True))
    def preview(self, item, context):
        return Preview(text="Healthy preview")
"#,
        );
        fs::OpenOptions::new()
            .append(true)
            .open(root.join(id).join("crikey.toml"))
            .unwrap()
            .write_all(b"\n[performance]\nsuggest-hard-timeout-ms = 500\n")
            .unwrap();
    }
    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[root],
        Some(scratch.subdir("index")),
        scratch.join("cache"),
        &DisabledPlugins::default(),
    );
    let initial = provider.drive_query(&mut pipeline, "selected", 1).unwrap();
    let blocked = modern_plugin("blocked");
    let healthy = modern_plugin("healthy");
    let item: u32 = initial
        .rows
        .iter()
        .find(|row| {
            matches!(
                &row.target,
                crikey_ui::ActionTarget::Result { owner, item } if owner == &blocked && item.0 == "selected"
            )
        })
        .expect("real deferred result")
        .label
        .split_whitespace()
        .last()
        .unwrap()
        .parse()
        .expect("producer pid");
    // Acquire the exact process handle and install bounded unwind rescue before
    // stopping it. A recycled PID can never receive the rescue signal.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, item as libc::pid_t, 0u32) as libc::c_int };
    assert!(raw >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
    let process = Arc::new(unsafe { OwnedFd::from_raw_fd(raw) });
    let rescue_process = Arc::clone(&process);
    let (release, released) = std::sync::mpsc::channel();
    let rescue = std::thread::spawn(move || {
        if released.recv_timeout(Duration::from_secs(5)).is_err() {
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    rescue_process.as_raw_fd(),
                    libc::SIGCONT,
                    std::ptr::null::<libc::siginfo_t>(),
                    0u32,
                );
            }
        }
    });
    // Stop the SDK's reader thread too: it cannot consume a byte of preview.
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                process.as_raw_fd(),
                libc::SIGSTOP,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        },
        0
    );
    wait_for_preview_observation(|| {
        fs::read_to_string(format!("/proc/{item}/status"))
            .ok()
            .filter(|status| {
                status
                    .lines()
                    .any(|line| line.starts_with("State:") && line.contains('T'))
            })
    });
    // A valid earlier complete-configuration write must also be covered by
    // preview ingress: otherwise even the tiny synchronous reset hangs.
    if prior_configuration {
        let configuration = std::collections::BTreeMap::from([(
            blocked.clone(),
            std::collections::BTreeMap::from([("setting".into(), "x".repeat(128 * 1024))]),
        )]);
        assert!(provider.publish_configuration(&configuration).is_empty());
        let stdin = fs::File::open(format!("/proc/{item}/fd/0")).unwrap();
        let capacity = unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_GETPIPE_SZ) };
        assert!(capacity > 0 && capacity < 128 * 1024);
        wait_for_preview_observation(|| {
            let mut available: libc::c_int = 0;
            assert_eq!(
                unsafe { libc::ioctl(stdin.as_raw_fd(), libc::FIONREAD, &mut available) },
                0
            );
            (available == capacity).then_some(())
        });
    }
    // The full preview exceeds the actual pipe capacity, and every child
    // thread is stopped. Neither prior-write nor request write can drain.
    let modern = ModernDriver::spawn(provider, pipeline, |_| {});
    let mut native_pipeline = QueryPipeline::new(PipelineConfig::default());
    let native_provider =
        crikey_app::NativeProvider::load(&mut native_pipeline, &[], &DisabledPlugins::default());
    let native = crikey_app::NativeDriver::spawn(native_provider, native_pipeline, Box::new(|_| {}));
    let (liveness_wake, liveness_wakes) = std::sync::mpsc::channel();
    let (allow_terminal, terminal_allowed) = std::sync::mpsc::channel();
    let terminal_allowed = Mutex::new(terminal_allowed);
    let gate_once = Arc::new(AtomicBool::new(true));
    let wake_gate = Arc::clone(&gate_once);
    let mut service = crikey_app::PreviewService::new(&native, &modern, move || {
        if wake_gate.swap(false, Ordering::AcqRel) {
            let _ = liveness_wake.send(());
            let _ = terminal_allowed
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(3));
        }
    });
    let search = crikey_app::SearchService::new(crikey_app::App::new());
    let mut model = crikey_ui::LauncherViewModel::new();
    model.activate();
    model.apply(crikey_ui::UiCommand::SetQuery("selected".into()));
    model.begin_generation(initial.generation);
    model.publish(
        initial.generation,
        initial
            .rows
            .iter()
            .filter(|row| {
                matches!(
                    &row.target,
                    crikey_ui::ActionTarget::Result { owner, item } if owner == &blocked && item.0 == "selected"
                )
            })
            .cloned()
            .collect(),
        false,
    );
    let started = std::time::Instant::now();
    service.synchronize(&mut model, &search);
    model.frame(); // consume Loading before the gated lifecycle publication
    liveness_wakes
        .recv_timeout(Duration::from_secs(7))
        .expect("producer liveness wake");
    service.synchronize(&mut model, &search);
    let transient = model.frame().and_then(|frame| frame.preview.status);
    let _ = allow_terminal.send(());
    assert!(
        matches!(transient, Some(crikey_ui::PreviewStatus::Unavailable(_))),
        "liveness must retire presentation before terminal delivery: {transient:?}"
    );
    let terminal = wait_for_preview_observation(|| {
        service.synchronize(&mut model, &search);
        match model.frame().and_then(|frame| frame.preview.status) {
            Some(crikey_ui::PreviewStatus::Error(reason)) => Some(crikey_ui::PreviewStatus::Error(reason)),
            Some(crikey_ui::PreviewStatus::Unavailable(_) | crikey_ui::PreviewStatus::Loading) | None => None,
            state => panic!("expected classified transport timeout, got {state:?}"),
        }
    });
    let elapsed = started.elapsed();
    // WNOWAIT never steals the host worker's child status. ECHILD on this
    // lifetime-qualified pidfd proves its original Child was already reaped.
    let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe {
            libc::waitid(
                libc::P_PIDFD,
                process.as_raw_fd() as _,
                &mut status,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        },
        -1
    );
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
    let _ = release.send(());
    rescue.join().unwrap();
    assert!(
        elapsed < Duration::from_secs(3),
        "send acknowledgement exceeded the call deadline: {elapsed:?}"
    );
    assert!(
        matches!(&terminal, crikey_ui::PreviewStatus::Error(reason)
        if reason == &crikey_python_host::HostError::Timeout.to_string()),
        "{terminal:?}"
    );

    let generations = crikey_core::GenerationTracker::new();
    generations.advance();
    let next = generations.advance();
    modern.submit(next, "selected again", 2, Vec::new(), false, 0);
    let outcome = wait_for_preview_observation(|| {
        modern.take_outcome().filter(|frame| {
            frame.generation == next
                && !frame.pending_plugins
                && frame.rows.iter().any(|row| {
                    matches!(
                        &row.target,
                        crikey_ui::ActionTarget::Result { owner, item } if owner == &healthy && item.0 == "selected"
                    )
                })
        })
    });
    model.apply(crikey_ui::UiCommand::SetQuery("selected again".into()));
    model.begin_generation(next);
    model.publish(
        next,
        outcome
            .rows
            .iter()
            .filter(|row| {
                matches!(
                    &row.target,
                    crikey_ui::ActionTarget::Result { owner, item } if owner == &healthy && item.0 == "selected"
                )
            })
            .cloned()
            .collect(),
        false,
    );
    let content = wait_for_preview_observation(|| {
        service.synchronize(&mut model, &search);
        model.frame().and_then(|frame| match frame.preview.status {
            Some(crikey_ui::PreviewStatus::Content(content)) => Some(content),
            _ => None,
        })
    });
    assert_eq!(
        content.content.text,
        Some(crikey_core::PreviewText::Plain("Healthy preview".into()))
    );
}

#[test]
fn successful_empty_preview_retires_on_real_idle_worker_death() {
    use std::io::Write as _;

    require_modern_interpreter();
    let scratch = Scratch::new("empty-preview-retirement");
    let root = scratch.subdir("plugins");
    let marker = scratch.join("exit-now");
    write_modern_plugin(
        &root,
        "empty",
        "plugin",
        "Fixture",
        &format!(
            r#"
import os, pathlib, threading, time
from crikey_sdk import Item, Plugin
class Fixture(Plugin):
    def suggest(self, query, context):
        context.emit(Item(stable_id="selected", label="Empty", target="selected", preview_deferred=True))
    def preview(self, item, context):
        def exit_when_signalled():
            while not pathlib.Path({marker:?}).exists():
                time.sleep(0.001)
            os._exit(21)
        threading.Thread(target=exit_when_signalled, daemon=True).start()
        return None
"#,
            marker = marker.to_str().unwrap()
        ),
    );
    fs::OpenOptions::new()
        .append(true)
        .open(root.join("empty/crikey.toml"))
        .unwrap()
        .write_all(b"\n[permissions]\nprocess = true\n")
        .unwrap();
    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[root],
        Some(scratch.subdir("index")),
        scratch.join("cache"),
        &DisabledPlugins::default(),
    );
    let initial = provider.drive_query(&mut pipeline, "empty", 1).unwrap();
    assert_eq!(initial.rows.len(), 1);
    let modern = ModernDriver::spawn(provider, pipeline, |_| {});
    let mut native_pipeline = QueryPipeline::new(PipelineConfig::default());
    let native_provider =
        crikey_app::NativeProvider::load(&mut native_pipeline, &[], &DisabledPlugins::default());
    let native = crikey_app::NativeDriver::spawn(native_provider, native_pipeline, Box::new(|_| {}));
    let (wake, wakes) = std::sync::mpsc::channel();
    let mut service = crikey_app::PreviewService::new(&native, &modern, move || {
        let _ = wake.send(());
    });
    let search = crikey_app::SearchService::new(crikey_app::App::new());
    let mut model = crikey_ui::LauncherViewModel::new();
    model.activate();
    model.apply(crikey_ui::UiCommand::SetQuery("empty".into()));
    model.begin_generation(initial.generation);
    model.publish(initial.generation, initial.rows.to_vec(), false);
    let selection = model.preview_selection().unwrap();
    wait_for_preview_observation(|| {
        service.synchronize(&mut model, &search);
        model.frame().filter(|frame| {
            assert!(
                frame.preview.link_target.is_none(),
                "Empty cannot authorize links"
            );
            frame.preview.status == Some(crikey_ui::PreviewStatus::Empty)
        })
    });
    while wakes.try_recv().is_ok() {}
    fs::write(marker, "").unwrap();
    // Only real lifecycle wakes drive reconciliation after the first paint.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        wakes
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .expect("idle lifecycle wake");
        service.synchronize(&mut model, &search);
        assert_eq!(model.preview_selection(), Some(selection.clone()));
        if let Some(frame) = model.frame() {
            assert!(frame.preview.link_target.is_none());
            if matches!(
                frame.preview.status,
                Some(crikey_ui::PreviewStatus::Unavailable(_))
            ) {
                break;
            }
        }
    }
}

#[test]
fn real_modern_preview_over_shared_root_budget_is_rejected_without_link_authority() {
    require_modern_interpreter();
    let scratch = Scratch::new("preview-shared-budget");
    let root = scratch.subdir("plugins");
    write_modern_plugin(
        &root,
        "preview-budget",
        "preview_budget",
        "Budget",
        r#"
from pathlib import Path
from crikey_sdk import Action, Item, Plugin, Preview, PreviewImage, PreviewValue
class Budget(Plugin):
    def build_catalog(self):
        # Large retained catalog content uses the independent catalog budget,
        # not a multi-megabyte publication under the 500ms suggest deadline.
        # Ten individually valid entries stay below the catalog's 1MiB item
        # cap and the complete 8MiB protocol frame cap.
        return [Item(stable_id=f"large-{index}", label=f"Large row {index}",
                     target=f"large-{index}",
                     description="r" * ((8 * 1024 * 1024 - 96 * 1024) // 10),
                     search_terms=["budget"], score_hint=10-index,
                     preview_deferred=True,
                     actions=[Action(action_id="open", label="Open",
                                     execution_policy="plugin")])
                for index in range(10)]
    def suggest(self, query, context):
        pass
    def preview(self, item, context):
        Path(__file__).with_name("preview-called").write_text(item.stable_id)
        return Preview(image=PreviewImage(128, 128, bytes(128 * 128 * 4)),
                       values=(PreviewValue("Link", "https://example.com/refused", "link"),))
    def execute(self, item, action_id, argument):
        witness = Path(__file__).with_name("ordinary-executed")
        pending = witness.with_suffix(".pending")
        pending.write_text(item.stable_id + ":" + action_id)
        pending.replace(witness)
"#,
    );
    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        std::slice::from_ref(&root),
        Some(scratch.subdir("index")),
        scratch.join("cache"),
        &DisabledPlugins::default(),
    );
    let plugin = modern_plugin("preview-budget");
    assert!(
        provider.plugins().contains(&plugin),
        "{:?}",
        provider.unavailable()
    );
    provider
        .request_catalog_build(&plugin, 1, Generation::ZERO)
        .expect("the real catalog build must be admitted");
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let build = loop {
        if let Some(result) = provider.take_catalog_results().into_iter().next() {
            match result {
                CatalogBuildResult::Complete(build) => break build,
                other => panic!(
                    "quota fixture catalog failed: {other:?}; dispatch failures: {:?}; pipeline errors: {:?}",
                    provider.dispatch_failures(),
                    pipeline.take_errors(),
                ),
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "quota fixture catalog did not complete; dispatch failures: {:?}; soft timeouts: {:?}; pipeline errors: {:?}",
            provider.dispatch_failures(),
            provider.soft_timeouts(),
            pipeline.take_errors(),
        );
        sleep(Duration::from_millis(2));
    };
    assert_eq!(build.plugin, plugin);
    assert_eq!(build.instance, 1);
    // Keep suggestions under their unchanged normal deadline. They must not
    // manufacture the catalog row or replace its producing worker.
    let suggestions = provider
        .drive_query(&mut pipeline, "budget", 0)
        .expect("the ordinary small suggestion callback must complete");
    assert!(
        provider.dispatch_failures().is_empty(),
        "quota fixture query failed: {:?}; soft timeouts: {:?}; pipeline errors: {:?}; intake: {:?}",
        provider.dispatch_failures(),
        provider.soft_timeouts(),
        pipeline.take_errors(),
        pipeline.intake_diagnostics(),
    );
    assert!(
        suggestions.rows.is_empty(),
        "only the accepted catalog supplies this row"
    );
    let mut search = crikey_app::SearchService::new(crikey_app::App::new());
    search
        .replace_catalog(&plugin, build.instance, build.items)
        .expect("the worker-produced catalog must pass real root admission");
    for stage in [
        crikey_app::StartupStage::WindowAndHotkey,
        crikey_app::StartupStage::PersistedCatalog,
        crikey_app::StartupStage::AcceptQueries,
    ] {
        search.complete_stage(stage).unwrap();
    }
    let generation = search
        .submit_query("budget")
        .expect("root catalog query is accepted");
    let rows = search.result_rows();
    // navigation::row_retained_bytes charges each description's capacity.
    // These genuine root rows leave less than 96KiB before row/identity/action
    // overhead. transient_bytes charges both decoded pixels and their upload:
    // this small 64KiB image adds at least 128KiB and exceeds the unchanged
    // 8MiB quota without a large preview serialization under its normal deadline.
    assert_eq!(
        rows.len(), 10,
        "worker catalog must reach current ranked root; hits: {:?}; dispatch failures: {:?}; soft timeouts: {:?}; pipeline errors: {:?}; intake: {:?}",
        search.results().iter().map(|hit| (&hit.item.plugin_id, &hit.item.stable_id)).collect::<Vec<_>>(),
        provider.dispatch_failures(),
        provider.soft_timeouts(),
        pipeline.take_errors(),
        pipeline.intake_diagnostics(),
    );
    let retained_descriptions: usize = rows.iter().map(|row| row.description.capacity()).sum();
    assert!(retained_descriptions >= 8 * 1024 * 1024 - 96 * 1024 - 10);
    assert!(retained_descriptions < 8 * 1024 * 1024);
    let row = &rows[0];
    assert!(matches!(
        &row.target,
        crikey_ui::ActionTarget::Result { owner, item }
            if owner == &plugin && item.0 == "large-0"
    ));
    assert!(rows
        .iter()
        .all(|row| row.description.len() == (8 * 1024 * 1024 - 96 * 1024) / 10));
    assert_eq!(row.deferred_preview, Some(crikey_ui::PreviewSource::Catalog));
    assert_eq!(row.default_action.as_ref().unwrap().action_id.0, "open");
    let modern = ModernDriver::spawn(provider, pipeline, |_| {});
    let mut native_pipeline = QueryPipeline::new(PipelineConfig::default());
    let native_provider =
        crikey_app::NativeProvider::load(&mut native_pipeline, &[], &DisabledPlugins::default());
    let native = crikey_app::NativeDriver::spawn(native_provider, native_pipeline, Box::new(|_| {}));
    let (wake, wakes) = std::sync::mpsc::channel();
    let mut service = crikey_app::PreviewService::new(&native, &modern, move || {
        let _ = wake.send(());
    });
    let mut router = PluginActionRouter::default();
    router
        .register_with_permissions(modern.permissions(), modern.action_executor())
        .unwrap();
    search.set_plugin_action_router(Arc::new(router));
    let mut model = crikey_ui::LauncherViewModel::new();
    model.activate();
    model.apply(crikey_ui::UiCommand::SetQuery("budget".into()));
    model.begin_generation(generation);
    model.publish(generation, rows, false);
    let selection = model.preview_selection().unwrap();
    service.synchronize(&mut model, &search);
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let frame = model.frame().unwrap();
        match frame.preview.status {
            Some(crikey_ui::PreviewStatus::Unavailable(reason)) => {
                assert!(reason.contains("resource limit"), "{reason}");
                assert!(frame.preview.link_target.is_none());
                assert_eq!(model.preview_selection().unwrap(), selection);
                assert_eq!(frame.rows[frame.selected].label, "Large row 0");
                assert_eq!(frame.query, "budget");
                assert_eq!(
                    fs::read_to_string(root.join("preview-budget/preview-called")).unwrap(),
                    "large-0",
                );
                break;
            }
            Some(crikey_ui::PreviewStatus::Error(reason)) => {
                panic!("real quota preview failed before shared-root admission: {reason}");
            }
            Some(crikey_ui::PreviewStatus::Content(_)) => {
                panic!("the shared retained-root quota must reject this otherwise valid preview");
            }
            _ => {}
        }
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .expect("real preview must produce a bounded terminal");
        wakes.recv_timeout(remaining).expect("worker completion wake");
        service.synchronize(&mut model, &search);
    }
    let Some(crikey_ui::UiEffect::Execute { owner, item, action }) =
        model.apply(crikey_ui::UiCommand::ExecuteDefault)
    else {
        panic!("preview quota refusal must leave the genuine root row executable");
    };
    assert_eq!(owner, plugin);
    assert_eq!(item.0, "large-0");
    assert_eq!(action.0, "open");
    let _receipt = search.execute_owned(&owner, &item, &action).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        match fs::read_to_string(root.join("preview-budget/ordinary-executed")) {
            Ok(executed) => {
                assert_eq!(executed, "large-0:open");
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("cannot read ordinary execution witness: {error}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the exact root callback must still execute after preview quota refusal",
        );
        sleep(Duration::from_millis(2));
    }
}

#[test]
fn catalog_only_deferred_preview_keeps_the_actual_producer_after_empty_suggest() {
    require_modern_interpreter();
    let scratch = Scratch::new("catalog-preview-origin");
    let root = scratch.subdir("plugins");
    write_modern_plugin(
        &root,
        "catalog-preview",
        "preview_plugin",
        "CatalogOnly",
        include_str!("../../../compatibility/test-plugins/modern-preview/preview_plugin.py"),
    );
    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[root],
        Some(scratch.subdir("index")),
        scratch.join("cache"),
        &DisabledPlugins::default(),
    );
    let plugin = modern_plugin("catalog-preview");
    assert!(
        provider.plugins().contains(&plugin),
        "{:?}",
        provider.unavailable()
    );
    provider
        .request_catalog_build(&plugin, 1, Generation::ZERO)
        .unwrap();
    // The slot is busy, not dead or startable: this query must not replace it.
    assert!(provider
        .drive_query(&mut pipeline, "empty", 1)
        .unwrap()
        .rows
        .is_empty());
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let build = loop {
        if let Some(result) = provider.take_catalog_results().into_iter().next() {
            let CatalogBuildResult::Complete(build) = result else {
                panic!("catalog must complete: {result:?}");
            };
            break build;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "catalog producer did not return"
        );
        sleep(Duration::from_millis(2));
    };
    let item = build
        .items
        .into_iter()
        .find(|item| item.stable_id.0 == "B")
        .unwrap();
    let frame = provider.drive_query(&mut pipeline, "empty", 2).unwrap();
    assert!(
        frame.rows.is_empty(),
        "catalog-only plugin must not manufacture suggestion state"
    );
    let modern = ModernDriver::spawn(provider, pipeline, |_| {});
    let mut native_pipeline = QueryPipeline::new(PipelineConfig::default());
    let native_provider =
        crikey_app::NativeProvider::load(&mut native_pipeline, &[], &DisabledPlugins::default());
    let native = crikey_app::NativeDriver::spawn(native_provider, native_pipeline, Box::new(|_| {}));
    let mut service = crikey_app::PreviewService::new(&native, &modern, || {});
    let search = crikey_app::SearchService::new(crikey_app::App::new());
    let mut model = crikey_ui::LauncherViewModel::new();
    model.activate();
    let _ = model.apply(crikey_ui::UiCommand::SetQuery("empty".into()));
    model.begin_generation(frame.generation);
    model.publish(
        frame.generation,
        vec![crikey_ui::ResultRow {
            target: crikey_ui::ActionTarget::Result {
                owner: item.plugin_id.clone(),
                item: item.stable_id.clone(),
            },
            source: Some(crikey_ui::ResultSource {
                owner: item.plugin_id,
                item: item.stable_id,
                kind: crikey_ui::ResultSourceKind::Ordinary,
            }),
            command_state: None,
            label: item.label,
            description: item.description,
            icon_reference: None,
            icon: None,
            category: String::new(),
            plugin_name: String::new(),
            highlights: Vec::new(),
            argument_hint: None,
            status: None,
            default_action: None,
            alternate_actions: Vec::new(),
            deferred_preview: Some(crikey_ui::PreviewSource::Catalog),
        }],
        false,
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        service.synchronize(&mut model, &search);
        match model.frame().and_then(|frame| frame.preview.status) {
            Some(crikey_ui::PreviewStatus::Content(content)) => {
                assert_eq!(
                    content.content.text,
                    Some(crikey_core::PreviewText::Plain("Selected B".into()))
                );
                break;
            }
            Some(crikey_ui::PreviewStatus::Error(reason) | crikey_ui::PreviewStatus::Unavailable(reason)) => {
                panic!("catalog producer rejected its own preview: {reason}")
            }
            _ => {}
        }
        assert!(
            std::time::Instant::now() < deadline,
            "catalog preview did not finish"
        );
        sleep(Duration::from_millis(2));
    }
}

#[test]
fn modern_catalog_preview_declaration_rebinds_without_selection_or_worker_change() {
    use std::io::Write as _;

    require_modern_interpreter();
    fn wait_for<T>(mut observe: impl FnMut() -> Option<T>) -> T {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(value) = observe() {
                return value;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "modern publication did not finish"
            );
            sleep(Duration::from_millis(2));
        }
    }
    for replacement in [true, false] {
        let scratch = Scratch::new("publication-preview");
        let root = scratch.subdir("plugins");
        let witnesses = scratch.subdir("witnesses");
        write_modern_plugin(
            &root,
            "publication",
            "preview_plugin",
            if replacement {
                "DeferredPublication"
            } else {
                "UnsupportedCatalog"
            },
            include_str!("../../../compatibility/test-plugins/modern-preview/preview_plugin.py"),
        );
        fs::write(
            root.join("publication/preview-witness-directory"),
            witnesses.to_str().unwrap(),
        )
        .unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(root.join("publication/crikey.toml"))
            .unwrap()
            .write_all(b"\n[permissions]\nprocess = true\n")
            .unwrap();
        let mut pipeline = QueryPipeline::new(PipelineConfig::default());
        let mut provider = ModernProvider::load(
            &mut pipeline,
            &[root],
            Some(scratch.subdir("index")),
            scratch.join("cache"),
            &DisabledPlugins::default(),
        );
        let owner = modern_plugin("publication");
        provider
            .request_catalog_build(&owner, 1, Generation::ZERO)
            .unwrap();
        let build = wait_for(|| provider.take_catalog_results().into_iter().next());
        let CatalogBuildResult::Complete(build) = build else {
            panic!("catalog failed")
        };
        let item = build
            .items
            .iter()
            .find(|item| item.stable_id.0 == "text")
            .unwrap()
            .clone();
        if replacement {
            assert!(build.items.iter().any(|item| item.stable_id.0 == "unmatched"
                && item.metadata.get("crikey.preview").map(String::as_str) == Some("deferred")));
        }
        let mut search = crikey_app::SearchService::new(crikey_app::App::new());
        search.replace_catalog(&owner, 1, build.items).unwrap();
        for stage in [
            crikey_app::StartupStage::WindowAndHotkey,
            crikey_app::StartupStage::PersistedCatalog,
            crikey_app::StartupStage::AcceptQueries,
        ] {
            search.complete_stage(stage).unwrap();
        }
        let generation = search.submit_query("Publication text").unwrap();
        let rows = search.result_rows();
        assert_eq!(rows.len(), 1);
        let modern = ModernDriver::spawn(provider, pipeline, |_| {});
        let mut native_pipeline = QueryPipeline::new(PipelineConfig::default());
        let native_provider =
            crikey_app::NativeProvider::load(&mut native_pipeline, &[], &DisabledPlugins::default());
        let native = crikey_app::NativeDriver::spawn(native_provider, native_pipeline, Box::new(|_| {}));
        let mut router = PluginActionRouter::default();
        router
            .register_with_permissions(modern.permissions(), modern.action_executor())
            .unwrap();
        search.set_plugin_action_router(Arc::new(router));
        let mut service = crikey_app::PreviewService::new(&native, &modern, || {});
        let mut model = crikey_ui::LauncherViewModel::new();
        model.activate();
        model.apply(crikey_ui::UiCommand::SetQuery("Publication text".into()));
        model.begin_generation(generation);
        model.publish(generation, rows, false);
        let selection = model.preview_selection().unwrap();
        assert_eq!(selection.item, item.stable_id);
        service.synchronize(&mut model, &search);
        let initial = model.frame().unwrap();
        let starts = fs::read_to_string(witnesses.join("starts")).unwrap();
        assert_eq!(starts.lines().count(), 1);
        if replacement {
            assert!(matches!(
                initial.preview.status,
                Some(crikey_ui::PreviewStatus::Content(_))
            ));
            modern.submit(generation, "Publication text", 1, Vec::new(), false, 0);
            wait_for(|| witnesses.join("suggest-started").exists().then_some(()));
            service.synchronize(&mut model, &search);
            assert!(!witnesses.join("preview-calls").exists());
            fs::write(witnesses.join("suggest-release"), "").unwrap();
            let outcome = wait_for(|| {
                modern.take_outcome().filter(|frame| {
                    frame.generation == generation
                        && !frame.pending_plugins
                        && frame.rows.iter().any(|row| {
                            row.source
                                .as_ref()
                                .is_some_and(|source| source.owner == owner && source.item == item.stable_id)
                        })
                })
            });
            model.publish(generation, outcome.rows.to_vec(), false);
            let admitted_selection = model.preview_selection().unwrap();
            assert_eq!(admitted_selection.view, selection.view);
            assert_eq!(admitted_selection.target, selection.target);
            assert_eq!(admitted_selection.generation, selection.generation);
            let selection = admitted_selection;
            let link_target = wait_for(|| {
                service.synchronize(&mut model, &search);
                let frame = model.frame()?;
                match frame.preview.status {
                    Some(crikey_ui::PreviewStatus::Content(content)) => {
                        assert_eq!(
                            content.content.text,
                            Some(crikey_core::PreviewText::Plain(format!(
                                "Publication preview from {}",
                                starts.trim()
                            )))
                        );
                        Some(frame.preview.link_target)
                    }
                    Some(
                        crikey_ui::PreviewStatus::Unavailable(reason)
                        | crikey_ui::PreviewStatus::Error(reason),
                    ) => {
                        panic!("same-producer replacement failed: {reason}")
                    }
                    _ => None,
                }
            });
            let mut row = model.selected_preview_row().unwrap().clone();
            row.description = "Cosmetic publication".into();
            model.publish(generation, vec![row], false);
            service.synchronize(&mut model, &search);
            assert_eq!(model.preview_selection(), Some(selection.clone()));
            let cosmetic = model.frame().unwrap();
            assert!(matches!(
                cosmetic.preview.status,
                Some(crikey_ui::PreviewStatus::Content(_))
            ));
            assert_eq!(cosmetic.preview.link_target, link_target);
            assert_eq!(
                fs::read_to_string(witnesses.join("preview-calls")).unwrap(),
                "text\n"
            );
            assert_eq!(fs::read_to_string(witnesses.join("starts")).unwrap(), starts);
            fs::write(witnesses.join("suggest-metadata"), "").unwrap();
            modern.submit(generation, "Publication text", 2, Vec::new(), false, 0);
            let outcome = wait_for(|| {
                modern.take_outcome().filter(|frame| {
                    frame.generation == generation
                        && !frame.pending_plugins
                        && frame.rows.iter().any(|row| {
                            row.source
                                .as_ref()
                                .is_some_and(|source| source.owner == owner && source.item == item.stable_id)
                                && row.deferred_preview.is_none()
                        })
                })
            });
            // The producer cache has changed, but this row is not admitted yet.
            service.synchronize(&mut model, &search);
            assert!(model.frame().is_none_or(|frame| matches!(
                frame.preview.status,
                Some(crikey_ui::PreviewStatus::Content(_))
            ) && frame.preview.link_target == link_target));
            model.publish(generation, outcome.rows.to_vec(), false);
            service.synchronize(&mut model, &search);
            let admitted_selection = model.preview_selection().unwrap();
            assert_eq!(admitted_selection.view, selection.view);
            assert_eq!(admitted_selection.target, selection.target);
            assert_eq!(admitted_selection.generation, selection.generation);
            let metadata = model.frame().unwrap();
            assert!(
                matches!(&metadata.preview.status, Some(crikey_ui::PreviewStatus::Content(content))
                if content.content.text == Some(crikey_core::PreviewText::Plain("Suggestion metadata".into())))
            );
            assert!(metadata.preview.link_target.is_none());
            assert_eq!(
                fs::read_to_string(witnesses.join("preview-calls")).unwrap(),
                "text\n"
            );
            assert_eq!(fs::read_to_string(witnesses.join("starts")).unwrap(), starts);
        } else {
            assert!(matches!(
                initial.preview.status,
                Some(crikey_ui::PreviewStatus::Unavailable(_))
            ));
            let mut row = model.selected_preview_row().unwrap().clone();
            row.description = "Still actionable".into();
            model.publish(generation, vec![row], false);
            service.synchronize(&mut model, &search);
            assert_eq!(model.preview_selection(), Some(selection));
            assert!(!witnesses.join("preview-calls").exists());
            assert_eq!(fs::read_to_string(witnesses.join("starts")).unwrap(), starts);
            let Some(crikey_ui::UiEffect::Execute { owner, item, action }) =
                model.apply(crikey_ui::UiCommand::ExecuteDefault)
            else {
                panic!("preview refusal must not disable ordinary execution")
            };
            assert!(matches!(
                search.execute_owned(&owner, &item, &action).unwrap().submission,
                crikey_app::ActionSubmission::Completed
            ));
            wait_for(|| {
                fs::read_to_string(witnesses.join("ordinary-executed"))
                    .ok()
                    .filter(|text| text == "ordinary execution")
            });
            assert_eq!(fs::read_to_string(witnesses.join("starts")).unwrap(), starts);
            assert!(!witnesses.join("preview-calls").exists());
        }
    }
}

#[test]
fn modern_action_submission_is_nonblocking_and_budgeted() {
    require_modern_interpreter();

    let scratch = Scratch::new("action-budget");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "action",
        "action_plugin",
        "ActionPlugin",
        ACTION_SOURCE,
    );

    let action_plugin = modern_plugin("action");
    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");
    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );
    assert!(
        provider.plugins().contains(&action_plugin),
        "the action plugin must load; unavailable: {:?}",
        provider.unavailable()
    );
    provider
        .drive_query(&mut pipeline, "action", 17)
        .expect("the action item must cross the live suggestion path");

    let item = Item {
        stable_id: ItemId("action-1".to_owned()),
        plugin_id: action_plugin.clone(),
        category: Category::PluginDefined("plugin-defined".to_owned()),
        label: "Action".to_owned(),
        description: String::new(),
        target: "target".to_owned(),
        search_terms: Vec::new(),
        icon_reference: None,
        argument_policy: ArgumentPolicy::Forbidden,
        hit_policy: HitPolicy::Recorded,
        score_hint: 0,
        metadata: std::collections::BTreeMap::new(),
        actions: vec![Action {
            action_id: ActionId("open".to_owned()),
            label: "Open".to_owned(),
            description: String::new(),
            applicable_categories: Vec::new(),
            icon_reference: None,
            execution_policy: ExecutionPolicy::Plugin,
        }],
    };
    let driver = ModernDriver::spawn(provider, pipeline, |_| {});
    let (action_wake, action_notification) = std::sync::mpsc::channel();
    driver.set_action_wake(move || {
        action_wake
            .send(())
            .expect("the action notification receiver remains alive");
    });
    let endpoint = driver.action_executor();
    let mut wrong_owner = item.clone();
    wrong_owner.plugin_id = modern_plugin("other");
    let ownership_error = endpoint
        .submit_plugin_action(&action_plugin, &wrong_owner, &ActionId("open".to_owned()), None)
        .expect_err("an item attributed to another plugin must never be dispatched here");
    assert!(
        ownership_error.to_string().contains("stale ownership"),
        "the provider must reject an item whose owner does not match the routed plugin: {ownership_error}",
    );

    let started = std::time::Instant::now();
    let first = endpoint
        .submit_plugin_action(&action_plugin, &item, &ActionId("open".to_owned()), None)
        .expect("the first action is admitted");
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "action submission must not wait for the slow child callback"
    );

    let refused = endpoint
        .submit_plugin_action(&action_plugin, &item, &ActionId("open".to_owned()), None)
        .expect_err("the shared action budget must refuse concurrent work");
    assert!(
        refused.to_string().contains("action budget"),
        "refusal must identify the action budget: {refused}"
    );

    // No further query or input drives the host: the supervised child must
    // notify it after publishing the terminal outcome, before any drain.
    action_notification
        .recv_timeout(Duration::from_secs(10))
        .expect("the slow action must wake the host without another query");
    let completions = endpoint.poll_plugin_actions();
    assert_eq!(completions.len(), 1, "exactly one action was admitted");
    let completion = completions.into_iter().next().unwrap();
    assert_eq!(completion.request_id, first);
    assert_eq!(completion.plugin, action_plugin);
    assert_eq!(completion.item_id, item.stable_id);
    assert_eq!(completion.action_id, Some(ActionId("open".to_owned())));
    assert_eq!(completion.outcome.unwrap(), crikey_app::ActionEffect::Completed);
    assert!(
        endpoint.poll_plugin_actions().is_empty(),
        "completion drains once"
    );
    drop(driver);
    let gone = endpoint
        .submit_plugin_action(&action_plugin, &item, &ActionId("open".to_owned()), None)
        .expect_err("an action submitted after the owning driver stops must be rejected");
    assert!(
        gone.to_string().contains("runtime stopped"),
        "a gone plugin must report dispatch failure instead of silently dropping the action: {gone}",
    );
}

#[test]
fn modern_router_rejects_duplicate_stable_ids_across_plugin_owners() {
    require_modern_interpreter();

    let scratch = Scratch::new("duplicate-action-id");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "alpha",
        "alpha_action",
        "ActionPlugin",
        ACTION_SOURCE,
    );
    write_modern_plugin(
        &plugins_root,
        "beta",
        "beta_action",
        "ActionPlugin",
        ACTION_SOURCE,
    );

    let index_root = scratch.subdir("index");
    let cache_root = scratch.join("cache");
    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(index_root),
        cache_root,
        &DisabledPlugins::default(),
    );
    assert_eq!(provider.plugins().len(), 2);
    provider
        .drive_query(&mut pipeline, "action", 17)
        .expect("both duplicate-id plugins must publish their current snapshots");

    let driver = ModernDriver::spawn(provider, pipeline, |_| {});
    let mut router = PluginActionRouter::default();
    router
        .register(driver.plugins(), driver.action_executor())
        .expect("the router registers each modern owner exactly once");
    let error = router
        .submit_by_item_id(&ItemId("action-1".to_owned()), &ActionId("open".to_owned()), None)
        .expect_err("a stable id shared by two owners must not be routed arbitrarily");
    assert!(
        error.to_string().contains("ambiguous ownership"),
        "duplicate stable ids must be rejected explicitly: {error}"
    );
    drop(driver);
}

#[test]
fn modern_plugin_icons_resolve_relative_to_the_package_directory() {
    require_modern_interpreter();

    let scratch = Scratch::new("package-icon");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "icons",
        "icon_plugin",
        "IconPlugin",
        r#"
from crikey_sdk.plugin import Item, Plugin

class IconPlugin(Plugin):
    def suggest(self, query, context):
        context.emit(Item(
            stable_id="icon-1",
            label="icon " + query.text,
            target="icon",
            icon_reference="icons/item.svg",
        ))
"#,
    );
    let package = plugins_root.join("icons");
    fs::create_dir_all(package.join("icons")).expect("icon directory is creatable");
    fs::write(
        package.join("icons/item.svg"),
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="#112233"/></svg>"##,
    )
    .expect("package icon is writable");

    let plugin = modern_plugin("icons");
    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(scratch.subdir("index")),
        scratch.join("cache"),
        &DisabledPlugins::default(),
    );
    assert!(
        provider.plugins().contains(&plugin),
        "the icon plugin must load; unavailable: {:?}",
        provider.unavailable()
    );

    let frame = provider
        .drive_query(&mut pipeline, "icon", 17)
        .expect("the icon plugin must publish a current frame");
    let row = frame
        .rows
        .iter()
        .find(|row| row.plugin_name == plugin.0)
        .expect("the icon plugin row is present");
    let image = row.icon.as_ref().expect("the package-relative icon resolves");
    assert_eq!((image.width(), image.height()), (48, 48));
    assert_eq!(&image.rgba()[..4], &[0x11, 0x22, 0x33, 0xff]);
    provider.shutdown(180);
}

/// A plugin that records every interpreter start and then kills the child on
/// its first `suggest`. The append-only `spawns` file makes the number of
/// interpreter startups countable from the test process, so a provider that
/// silently respawns a crashed worker is observable rather than merely slow.
const CRASH_COUNTER_SOURCE: &str = "\
import os

from crikey_sdk.plugin import Plugin

with open(os.path.join(os.path.dirname(__file__), \"spawns\"), \"a\") as marker:
    marker.write(\"x\")


class CrashCounter(Plugin):
    def suggest(self, query, context):
        os._exit(1)
";

/// A deliberately slow-starting plugin: the import blocks long enough for the
/// test to supersede the query that triggered it. `importing` announces that a
/// startup handshake is under way; `queries` appends the text of every query
/// the child was actually asked about, so work done for an obsolete generation
/// is observable after the fact.
const SLOW_START_SOURCE: &str = "\
import os
import time

from crikey_sdk.plugin import Item, Plugin

with open(os.path.join(os.path.dirname(__file__), \"importing\"), \"w\") as marker:
    marker.write(\"1\")
time.sleep(1.0)


class SlowStart(Plugin):
    def suggest(self, query, context):
        with open(os.path.join(os.path.dirname(__file__), \"queries\"), \"a\") as log:
            log.write(query.text + \"\\n\")
        context.emit(
            Item(stable_id=\"slow-1\", label=\"slow \" + query.text, target=\"slow\")
        )
";

/// Every frame a driver published, each with the plugins that contributed rows
/// to it.
type PublishedFrames = Arc<Mutex<Vec<(Generation, Vec<String>)>>>;

/// Number of interpreter startups the plugin at `dir` has recorded.
fn recorded_spawns(dir: &Path) -> usize {
    fs::read_to_string(dir.join("spawns")).map_or(0, |text| text.trim().len())
}

/// The queries the plugin at `dir` was actually asked about, in order.
fn recorded_queries(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("queries"))
        .map_or_else(|_| Vec::new(), |text| text.lines().map(str::to_owned).collect())
}

#[test]
fn a_crashed_worker_is_spawned_once_and_stays_reported_unavailable() {
    require_modern_interpreter();

    let scratch = Scratch::new("no-respawn");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins_root,
        "healthy",
        "healthy_plugin",
        "Healthy",
        HEALTHY_SOURCE,
    );
    write_modern_plugin(
        &plugins_root,
        "crashcounter",
        "crash_counter_plugin",
        "CrashCounter",
        CRASH_COUNTER_SOURCE,
    );

    let healthy = modern_plugin("healthy");
    let crashy = modern_plugin("crashcounter");
    let crashy_dir = plugins_root.join("crashcounter");

    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(scratch.subdir("index")),
        scratch.join("cache"),
        &DisabledPlugins::default(),
    );
    assert!(
        provider.plugins().contains(&healthy) && provider.plugins().contains(&crashy),
        "both plugins load before the crash; unavailable: {:?}",
        provider.unavailable(),
    );
    assert_eq!(
        recorded_spawns(&crashy_dir),
        0,
        "a default-lazy plugin must not start an interpreter before its first query",
    );

    // Five keystrokes. The first starts the interpreter and crashes it; every
    // later one must find the worker retired rather than start it again. This
    // is the mutation the count kills: dropping the crashed worker from the
    // pool made the next query's "no worker here" branch indistinguishable from
    // a lazy plugin that had never started, so each keystroke paid a fresh
    // interpreter startup and re-ran the plugin's import side effects.
    for iteration in 0..5 {
        let now = 100 * (iteration as u64 + 1);
        let frame = provider.drive_query(&mut pipeline, &format!("report {iteration}"), now);
        assert!(
            frame.is_some_and(|frame| frame.rows.iter().any(|row| row.plugin_name == healthy.0)),
            "the healthy sibling keeps serving on query {iteration} despite the crash",
        );
    }

    assert_eq!(
        recorded_spawns(&crashy_dir),
        1,
        "a crashing plugin is started exactly once, not once per keystroke",
    );

    // Reported for as long as it stays failed, with its reason — not named once
    // and then quietly retried.
    let failed = provider.failed_workers();
    let reason = failed
        .iter()
        .find(|(id, _)| id == &crashy)
        .map(|(_, reason)| reason.clone())
        .unwrap_or_else(|| panic!("the crashed plugin stays reported as unavailable; saw {failed:?}"));
    assert!(
        !reason.trim().is_empty(),
        "the unavailable report must carry an attributable reason",
    );
    assert!(
        !failed.iter().any(|(id, _)| id == &healthy),
        "the healthy sibling must never be reported unavailable; saw {failed:?}",
    );

    // Only an explicit supervised restart may start the plugin again.
    assert!(
        provider.restart_worker(&healthy).is_err(),
        "restarting a plugin whose worker never failed is a caller bug, not a no-op",
    );
    provider
        .restart_worker(&crashy)
        .expect("a failed worker is restartable under supervision");
    assert!(
        provider.failed_workers().iter().all(|(id, _)| id != &crashy),
        "a supervised restart clears the failed verdict",
    );
    provider.drive_query(&mut pipeline, "report again", 600);
    assert_eq!(
        recorded_spawns(&crashy_dir),
        2,
        "the supervised restart is real: exactly one further interpreter start",
    );
    assert!(
        provider.failed_workers().iter().any(|(id, _)| id == &crashy),
        "crashing again returns the plugin to the reported-unavailable state",
    );

    provider.shutdown(700);
}

#[test]
fn a_superseded_lazy_startup_abandons_its_obsolete_target_list() {
    require_modern_interpreter();

    let scratch = Scratch::new("supersede-startup");
    let plugins_root = scratch.subdir("plugins");
    let names = ["alpha", "beta", "gamma"];
    for name in names {
        write_modern_plugin(
            &plugins_root,
            name,
            "slow_start_plugin",
            "SlowStart",
            SLOW_START_SOURCE,
        );
    }

    // Force the synchronous answer to span intake turns: a one-shot present
    // would strand two final batches even though all three children answered.
    let mut config = PipelineConfig::default();
    config.drain_budget.total_batches = 1;
    let mut pipeline = QueryPipeline::new(config);
    let provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root.clone()],
        Some(scratch.subdir("index")),
        scratch.join("cache"),
        &DisabledPlugins::default(),
    );
    for name in names {
        assert!(
            provider.plugins().contains(&modern_plugin(name)),
            "the slow-starting plugin `{name}` must load; unavailable: {:?}",
            provider.unavailable(),
        );
    }

    // Every published frame, with the plugins that contributed rows to it.
    let published: PublishedFrames = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&published);
    let (pending_sender, pending_receiver) = std::sync::mpsc::channel();
    let driver = ModernDriver::spawn(provider, pipeline, move |frame| {
        pending_sender
            .send(frame.pending_plugins)
            .expect("the publication observer is alive");
        sink.lock().expect("the publish sink is not poisoned").push((
            frame.generation,
            frame.rows.iter().map(|row| row.plugin_name.clone()).collect(),
        ));
    });

    let older = Generation::from_raw(1);
    let newer = Generation::from_raw(2);
    driver.submit(older, "obsolete", 17, Vec::new(), false, 0);

    // Supersede while the first plugin's startup handshake is still blocked in
    // its import. Bounded poll on the child's own marker, never a sleep used to
    // order events.
    let mut starting = false;
    for _ in 0..2_000 {
        if names
            .iter()
            .any(|name| plugins_root.join(name).join("importing").is_file())
        {
            starting = true;
            break;
        }
        sleep(Duration::from_millis(5));
    }
    assert!(
        starting,
        "a lazy startup must be under way before the supersession",
    );
    driver.submit(newer, "current", 18, Vec::new(), false, 0);

    let mut newest_rows = None;
    for _ in 0..4_000 {
        newest_rows = published
            .lock()
            .expect("the publish sink is not poisoned")
            .iter()
            .find(|(generation, _)| *generation == newer)
            .map(|(_, plugins)| plugins.clone());
        if newest_rows.is_some() {
            break;
        }
        sleep(Duration::from_millis(5));
    }
    let newest_rows = newest_rows.expect("the newest generation must be the one that publishes");
    assert!(
        !pending_receiver
            .try_recv()
            .expect("the published frame reports whether any work remains"),
        "a synchronous final answer must not leave plugin batches pending",
    );
    for name in names {
        assert!(
            newest_rows.contains(&modern_plugin(name).0),
            "the published frame must carry every plugin's rows; saw {newest_rows:?}",
        );
    }

    // The heart of it: once superseded, the obsolete generation abandons its
    // remaining targets instead of starting them and asking them all in turn.
    // Without that, every plugin answers the obsolete query first and the newest
    // one queues behind the whole startup chain.
    for name in names {
        let asked = recorded_queries(&plugins_root.join(name));
        assert!(
            !asked.iter().any(|text| text == "obsolete"),
            "`{name}` must never be asked the superseded query; asked {asked:?}",
        );
        assert_eq!(
            asked,
            vec!["current".to_owned()],
            "`{name}` answers exactly the newest query",
        );
    }

    let generations = published
        .lock()
        .expect("the publish sink is not poisoned")
        .iter()
        .map(|(generation, _)| *generation)
        .collect::<Vec<_>>();
    assert!(
        generations.iter().all(|generation| *generation == newer),
        "an obsolete generation must never publish; saw {generations:?}",
    );

    drop(driver);
}

/// A catalog-persistence refusal must reach the host even when the plugin it
/// belongs to never loads.
///
/// Spec 22.1 requires a refusal to withdraw a slice an earlier run persisted
/// whether or not the plugin publishes. Reading declarations off the loaded set
/// would miss exactly the cases that matter most: the plugin whose worker will
/// not start is the one whose last-known catalog is stalest, and the one the
/// user is most likely to be served from cache.
#[test]
fn a_persistence_refusal_survives_a_plugin_that_fails_to_load() {
    let scratch = Scratch::new("persistence-declaration");
    let plugins_root = scratch.subdir("plugins");
    let dir = plugins_root.join("volatile");
    fs::create_dir_all(&dir).expect("plugin directory is creatable");
    // A parseable manifest that refuses persistence, whose only entrypoint is
    // for a platform this host is not, so discovery records it unavailable and
    // it never reaches the loaded set.
    fs::write(
        dir.join("crikey.toml"),
        "manifest-version = 1\n\
         \n\
         [plugin]\n\
         id = \"volatile\"\n\
         name = \"volatile\"\n\
         version = \"1.0.0\"\n\
         runtime = \"python\"\n\
         entrypoint.plan9-mips = \"no_such_module:Missing\"\n\
         \n\
         [catalog]\n\
         persist = false\n",
    )
    .expect("manifest is writable");

    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(scratch.subdir("index")),
        scratch.join("cache"),
        &DisabledPlugins::default(),
    );

    assert!(
        provider.plugins().is_empty(),
        "the fixture must actually fail to load, or this proves nothing"
    );
    let declared = provider.catalog_declarations();
    assert_eq!(
        declared
            .iter()
            .find(|(plugin, _)| plugin.0 == "modern.volatile")
            .map(|(_, persist)| *persist),
        Some(false),
        "the refusal must be reported even though the plugin is unavailable, got {declared:?}"
    );
}

/// The ordinary case still reports, so the test above is not passing because
/// declarations are reported for everything regardless of content.
#[test]
fn a_loaded_plugin_reports_the_default_persistence() {
    let scratch = Scratch::new("persistence-default");
    let plugins_root = scratch.subdir("plugins");
    write_modern_plugin(&plugins_root, "healthy", "healthy", "Healthy", HEALTHY_SOURCE);

    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let provider = ModernProvider::load(
        &mut pipeline,
        &[plugins_root],
        Some(scratch.subdir("index")),
        scratch.join("cache"),
        &DisabledPlugins::default(),
    );

    assert_eq!(
        provider
            .catalog_declarations()
            .iter()
            .find(|(plugin, _)| plugin.0 == "modern.healthy")
            .map(|(_, persist)| *persist),
        Some(true),
        "a manifest that says nothing permits persistence"
    );
}

#[test]
fn real_modern_standard_routes_keep_frozen_namespaces_and_retire_cancelled_sources() {
    use crikey_app::ActionEffect;
    use crikey_core::structured_arguments::*;
    use crikey_core::structured_view::*;
    use std::num::NonZeroU64;
    use std::time::Instant;
    require_modern_interpreter();
    let scratch = Scratch::new("standard-routes");
    let plugins = scratch.subdir("plugins");
    write_modern_plugin(
        &plugins,
        "views",
        "views_plugin",
        "ViewsPlugin",
        include_str!("../../../compatibility/test-plugins/modern-views/views_plugin.py"),
    );
    let owner = modern_plugin("views");
    let mut pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut provider = ModernProvider::load(
        &mut pipeline,
        &[plugins],
        Some(scratch.subdir("index")),
        scratch.join("cache"),
        &DisabledPlugins::default(),
    );
    assert!(
        provider.plugins().contains(&owner),
        "{:?}",
        provider.unavailable()
    );
    provider
        .request_catalog_build(&owner, 1, Generation::ZERO)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(result) = provider.take_catalog_results().into_iter().next() {
            assert!(matches!(result, CatalogBuildResult::Complete(_)), "{result:?}");
            break;
        }
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(2));
    }
    let driver = ModernDriver::spawn(provider, pipeline, |_| {});
    let executor = driver.action_executor();
    let wait = |expected: &crikey_app::ActionRequestId| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(completion) = executor.poll_plugin_actions().into_iter().next() {
                assert_eq!(&completion.request_id, expected);
                break completion.outcome;
            }
            assert!(
                Instant::now() < deadline,
                "modern foreground callback did not terminate"
            );
            sleep(Duration::from_millis(2));
        }
    };
    let root_source = executor
        .root_actionless_source(&owner, &ItemId("shared".into()), None)
        .unwrap();
    let root = executor
        .submit_actionless(&owner, &ItemId("shared".into()), &root_source)
        .unwrap();
    let producer = match wait(&root).unwrap() {
        ActionEffect::Navigate {
            outcome: StructuredRouteOutcome::Push(route),
            producer,
        } => {
            assert_eq!(route.0, "gallery");
            producer
        }
        effect => panic!("root outcome was discarded: {effect:?}"),
    };
    let request = |route: &str, surface: u64| ViewRequest {
        mode: ViewRequestMode::Open,
        route: RouteId(route.into()),
        session: ViewSessionIdentity {
            logical_view: NonZeroU64::new(surface).unwrap(),
            surface: NonZeroU64::new(surface).unwrap(),
        },
        previous_revision: None,
        state: None,
        query: String::new(),
        scroll: None,
        reason: ViewRefreshReason::Explicit,
    };
    let open = |request: ViewRequest| {
        let id = executor.request_view(&owner, producer, request).unwrap();
        match wait(&id).unwrap() {
            ActionEffect::View(reply) => reply,
            effect => panic!("not a descriptor: {effect:?}"),
        }
    };
    let key = |action: Option<&str>| ExecutableKey {
        target: OwnedItem {
            owner: owner.clone(),
            item: ItemId("shared".into()),
        },
        action: action.map(|action| ActionId(action.into())),
    };
    let host_state = |reply: &ViewReply| HostViewState {
        selected: Some(key(None).target),
        scope: None,
        input: match &reply.descriptor.view {
            StandardView::Form(form) => Some(form.submit.clone()),
            _ => None,
        },
    };
    let gallery = open(request("gallery", 1));
    let mut refresh = request("gallery", 1);
    refresh.mode = ViewRequestMode::Refresh;
    refresh.previous_revision = Some(gallery.context.revision);
    refresh.state = Some(host_state(&gallery));
    refresh.query = "coalesce".into();
    struct ReleaseCoalescingCallback(PathBuf);
    impl Drop for ReleaseCoalescingCallback {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, b"release");
        }
    }
    let release = ReleaseCoalescingCallback(scratch.path.join("plugins/views/route-coalesce-release"));
    let pending_refresh = executor.request_view(&owner, producer, refresh).unwrap();
    let running = scratch.path.join("plugins/views/route-coalesce-running");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !running.is_file() {
        assert!(
            Instant::now() < deadline,
            "delayed Refresh never entered the actual worker"
        );
        sleep(Duration::from_millis(2));
    }
    let mut latest_query = String::new();
    for intent in ["coalesced-a", "coalesced-b", "coalesced-latest"] {
        latest_query.clear();
        latest_query.push_str(intent);
    }
    fs::write(&release.0, b"release").unwrap();
    let replacement = match wait(&pending_refresh).unwrap() {
        ActionEffect::View(reply) => reply,
        effect => panic!("uncancelled Refresh lost its actual revision: {effect:?}"),
    };
    assert_eq!(replacement.context.session, gallery.context.session);
    let previous = replacement.context.revision;
    let mut latest = request("gallery", 1);
    latest.mode = ViewRequestMode::Refresh;
    latest.previous_revision = Some(previous);
    latest.state = Some(host_state(&replacement));
    latest.scroll = Some(ScrollAnchor {
        item: key(None).target,
        row_offset: 7,
    });
    latest.query = latest_query;
    latest.reason = ViewRefreshReason::Query;
    let replacement = open(latest);
    assert_eq!(replacement.context.session, gallery.context.session);
    assert_ne!(replacement.context.revision, previous);
    assert!(replacement.descriptor.title.contains("coalesced-latest"));
    assert!(!replacement.descriptor.title.contains("coalesced-a"));
    fs::remove_file(running).unwrap();
    let mut removal = request("gallery", 1);
    removal.mode = ViewRequestMode::Refresh;
    removal.previous_revision = Some(replacement.context.revision);
    removal.state = Some(host_state(&replacement));
    removal.scroll = Some(ScrollAnchor {
        item: key(None).target,
        row_offset: 7,
    });
    removal.query = "remove-selected".into();
    removal.reason = ViewRefreshReason::Query;
    let removed = open(removal);
    assert_eq!(removed.context.session, replacement.context.session);
    assert!(
        removed.descriptor.definitions.is_empty(),
        "filter replacement must actually remove the selected executable"
    );
    assert!(
        executor
            .submit_view_action(
                &owner,
                &replacement.context,
                &host_state(&replacement),
                &key(Some("open")),
                None
            )
            .is_err(),
        "old revision cannot execute a removed target"
    );
    assert!(
        executor
            .submit_view_action(
                &owner,
                &removed.context,
                &host_state(&replacement),
                &key(Some("open")),
                None
            )
            .is_err(),
        "restore intent never authorizes a target absent from the current descriptor"
    );
    let mut restore = request("gallery", 1);
    restore.mode = ViewRequestMode::Refresh;
    restore.previous_revision = Some(removed.context.revision);
    restore.state = Some(host_state(&replacement));
    restore.scroll = Some(ScrollAnchor {
        item: key(None).target,
        row_offset: 7,
    });
    restore.query = "coalesced-latest".into();
    restore.reason = ViewRefreshReason::Query;
    let replacement = open(restore);
    assert_ne!(replacement.context.revision, removed.context.revision);
    assert_eq!(replacement.context.session, removed.context.session);
    assert!(
        executor
            .submit_view_action(
                &owner,
                &removed.context,
                &host_state(&replacement),
                &key(Some("open")),
                None
            )
            .is_err(),
        "removed-descriptor events cannot borrow the restored definitions"
    );
    let mut unselected = host_state(&replacement);
    unselected.selected = None;
    assert!(
        executor
            .submit_view_action(
                &owner,
                &replacement.context,
                &unselected,
                &key(Some("open")),
                None
            )
            .is_err(),
        "unselected definitions must not execute"
    );
    let mut outside_scope = host_state(&replacement);
    outside_scope.scope = Some(crikey_core::result_presentation::ScopeId("empty".into()));
    assert!(
        executor
            .submit_view_action(
                &owner,
                &replacement.context,
                &outside_scope,
                &key(Some("open")),
                None
            )
            .is_err(),
        "a declared scope cannot borrow a hidden definition"
    );
    assert!(!executor.view_current(&owner, &gallery.context));
    assert!(executor.view_current(&owner, &replacement.context));
    assert!(executor
        .submit_view_action(
            &owner,
            &gallery.context,
            &host_state(&gallery),
            &key(Some("open")),
            None
        )
        .is_err());
    assert!(
        executor
            .submit_view_action(
                &owner,
                &replacement.context,
                &host_state(&replacement),
                &key(None),
                None
            )
            .is_err(),
        "actionless root item must not override route explicit action"
    );
    let id = executor
        .submit_view_action(
            &owner,
            &replacement.context,
            &host_state(&replacement),
            &key(Some("open")),
            None,
        )
        .unwrap();
    assert!(
        matches!(wait(&id).unwrap(), ActionEffect::Navigate { outcome: StructuredRouteOutcome::Push(RouteId(route)), producer: actual } if route == "detail" && actual == producer)
    );
    let detail = open(request("detail", 2));
    executor
        .validate_view_link(
            &owner,
            &detail.context,
            &host_state(&detail),
            "https://example.org/",
        )
        .unwrap();
    assert!(executor
        .validate_view_link(
            &owner,
            &detail.context,
            &host_state(&detail),
            "https://example.org/not-admitted"
        )
        .is_err());
    assert!(
        executor
            .submit_view_action(
                &owner,
                &detail.context,
                &host_state(&detail),
                &key(Some("open")),
                None
            )
            .is_err(),
        "other route action must not resolve after replacement"
    );
    let id = executor
        .submit_view_action(
            &owner,
            &detail.context,
            &host_state(&detail),
            &key(Some("configure")),
            None,
        )
        .unwrap();
    assert!(
        matches!(wait(&id).unwrap(), ActionEffect::Navigate { outcome: StructuredRouteOutcome::Push(RouteId(route)), .. } if route == "form")
    );
    let form = open(request("form", 3));
    let values = |name: &str| {
        ArgumentValues(std::collections::BTreeMap::from([
            (
                FieldId("name".into()),
                StructuredValue::NonSecret(NonSecretValue::Text(name.into())),
            ),
            (
                FieldId("password".into()),
                StructuredValue::Password(Password::new("private-route-value".into()).unwrap()),
            ),
            (
                FieldId("region".into()),
                StructuredValue::NonSecret(NonSecretValue::Dropdown(OptionId("local".into()))),
            ),
        ]))
    };
    let mut unfocused = host_state(&form);
    unfocused.input = None;
    assert!(
        executor
            .submit_view_typed(&owner, &form.context, &unfocused, &key(None), values("accepted"))
            .is_err(),
        "typed submission requires the current P3 input target"
    );
    let id = executor
        .submit_view_typed(
            &owner,
            &form.context,
            &host_state(&form),
            &key(None),
            values("reject"),
        )
        .unwrap();
    assert!(matches!(
        wait(&id).unwrap(),
        ActionEffect::Typed(SubmissionOutcome::InvalidFields(_))
    ));
    let id = executor
        .submit_view_typed(
            &owner,
            &form.context,
            &host_state(&form),
            &key(None),
            values("accepted"),
        )
        .unwrap();
    assert!(
        matches!(wait(&id).unwrap(), ActionEffect::Navigate { outcome: StructuredRouteOutcome::Replace(RouteId(route)), producer: actual } if route == "done" && actual == producer)
    );
    executor.retire_view(&owner, form.context.session);
    assert!(executor
        .submit_view_typed(
            &owner,
            &form.context,
            &host_state(&form),
            &key(None),
            values("accepted")
        )
        .is_err());
    // Back opens directly, even though this route has never been produced by a root action.
    let list = open(request("list", 4));
    let id = executor
        .submit_view_action(&owner, &list.context, &host_state(&list), &key(None), None)
        .unwrap();
    assert!(
        matches!(wait(&id).unwrap(), ActionEffect::Navigate { outcome: StructuredRouteOutcome::Replace(RouteId(route)), .. } if route == "detail")
    );
    executor.retire_view(&owner, list.context.session);
    let required = open(request("required", 40));
    assert!(
        executor
            .submit_view_action(
                &owner,
                &required.context,
                &host_state(&required),
                &key(None),
                None
            )
            .is_err(),
        "required actionless arguments cannot be omitted"
    );
    assert!(
        executor
            .submit_view_action(
                &owner,
                &required.context,
                &host_state(&required),
                &key(None),
                Some("")
            )
            .is_err(),
        "required actionless arguments cannot be empty"
    );
    let id = executor
        .submit_view_action(
            &owner,
            &required.context,
            &host_state(&required),
            &key(None),
            Some("provided"),
        )
        .unwrap();
    assert!(
        matches!(wait(&id).unwrap(), ActionEffect::Navigate { outcome: StructuredRouteOutcome::Replace(RouteId(route)), producer: actual } if route == "list" && actual == producer)
    );
    executor.retire_view(&owner, required.context.session);
    let mut delayed = request("gallery", 5);
    delayed.query = "delay".into();
    let id = executor.request_view(&owner, producer, delayed).unwrap();
    let running = scratch.path.join("plugins/views/route-running");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !running.is_file() {
        assert!(
            Instant::now() < deadline,
            "the real structured callback never entered"
        );
        sleep(Duration::from_millis(2));
    }
    assert!(executor.cancel_plugin_action(&id));
    assert!(wait(&id).is_err());
    let root_source = executor
        .root_actionless_source(&owner, &ItemId("shared".into()), None)
        .unwrap();
    let root = executor
        .submit_actionless(&owner, &ItemId("shared".into()), &root_source)
        .unwrap();
    assert!(
        matches!(wait(&root).unwrap(), ActionEffect::Navigate { producer: actual, .. } if actual == producer)
    );
    let mut death = request("gallery", 6);
    death.query = "source-death".into();
    let id = executor.request_view(&owner, producer, death).unwrap();
    assert!(wait(&id).is_err());
    assert!(
        executor
            .request_view(&owner, producer, request("gallery", 7))
            .is_err(),
        "owner death must not reacquire a worker for an existing route"
    );
}
