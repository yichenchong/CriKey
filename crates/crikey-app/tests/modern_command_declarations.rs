//! Real-worker declaration intake. These are backend regressions, not P4 UI acceptance.
use crikey_app::{
    CatalogBuildResult, DisabledPlugins, ModernDriver, ModernProvider, PipelineConfig, QueryPipeline,
};
use crikey_core::{
    command::{CommandAvailability, ExecutableTarget},
    Generation, PluginId,
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

include!("support/command_fallback_evidence.rs");

struct Fixture {
    root: PathBuf,
}
impl Fixture {
    fn load(commands: &str) -> (Self, ModernProvider, QueryPipeline) {
        Self::load_packages(&[("fixture", commands)])
    }
    fn load_packages(packages: &[(&str, &str)]) -> (Self, ModernProvider, QueryPipeline) {
        Self::load_packages_with_policy(packages, &DisabledPlugins::default())
    }
    fn load_packages_with_policy(
        packages: &[(&str, &str)],
        disabled: &DisabledPlugins,
    ) -> (Self, ModernProvider, QueryPipeline) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "crikey-modern-commands-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for (id, commands) in packages {
            let package = root.join("plugins").join(id);
            fs::create_dir_all(&package).unwrap();
            fs::write(package.join("crikey.toml"), format!("manifest-version = 1\n[plugin]\nid = \"{id}\"\nname = \"Fixture\"\nversion = \"1.0.0\"\nruntime = \"python\"\nentrypoint = \"commands_plugin:Fixture\"\n[python]\nrequires-python = \">=3.12\"\n")).unwrap();
            fs::write(
                package.join("commands_plugin.py"),
                format!("{SOURCE}\n{commands}\n"),
            )
            .unwrap();
        }
        let mut pipeline = QueryPipeline::new(PipelineConfig::default());
        let provider = ModernProvider::load(
            &mut pipeline,
            &[root.join("plugins")],
            None,
            root.join("cache"),
            disabled,
        );
        let mut expected: Vec<_> = packages
            .iter()
            .map(|(id, _)| PluginId(format!("modern.{id}")))
            .filter(|owner| !disabled.blocks(owner))
            .collect();
        expected.sort();
        assert_eq!(
            provider.plugins(),
            expected.as_slice(),
            "{:?}",
            provider.unavailable()
        );
        (Self { root }, provider, pipeline)
    }
    fn marker(&self, name: &str) -> PathBuf {
        self.root.join("plugins/fixture").join(name)
    }
    fn events(&self) -> String {
        fs::read_to_string(self.marker("events")).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn owner() -> PluginId {
    PluginId("modern.fixture".into())
}
fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(Instant::now() < deadline, "real worker did not complete");
        thread::sleep(Duration::from_millis(1));
    }
}
fn drain(provider: &mut ModernProvider) -> CatalogBuildResult {
    let mut outcome = None;
    wait_for(|| {
        outcome = provider.take_catalog_results().into_iter().next();
        outcome.is_some()
    });
    outcome.unwrap()
}
fn build(provider: &mut ModernProvider, instance: u64) -> u64 {
    let request = provider
        .request_catalog_build(&owner(), instance, Generation::ZERO)
        .unwrap();
    assert!(matches!(drain(provider), CatalogBuildResult::Complete(_)));
    request
}
const SOURCE: &str = r#"
import os
import time
from pathlib import Path
from crikey_sdk.plugin import Action, Command, Item, Plugin
ROOT = Path(__file__).parent

def record(event):
    with (ROOT / 'events').open('a') as output:
        output.write(event + ':' + str(os.getpid()) + '\n')

class Fixture(Plugin):
    def start(self):
        self.catalog_built = False
        record('start')

    def build_catalog(self):
        self.catalog_built = True
        record('catalog')
        return [Item(stable_id='installed', label='Catalog item', target='target',
                     actions=[Action(action_id='run', label='Run', execution_policy='plugin'),
                              Action(action_id='host', label='Host', execution_policy='host-mediated'),
                              Action(action_id='wrong-category', label='Wrong category',
                                     execution_policy='plugin', applicable_categories=('url',))])]

    def suggest(self, query, context):
        context.emit(Item(stable_id='transient', label='Transient', target='target',
                          metadata={'command_id': 'not-authority'}))

    def stop(self):
        record('stop')
"#;
// Reuse the supervised Native fixture to establish legal mixed-runtime
// capacity pressure; the Modern owners below still traverse real catalog,
// declaration, router, admission and execution paths.
mod native_capacity {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, LazyLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use crikey_app::{
        CatalogBuildResult, DisabledPlugins, NativeCommandSnapshot, NativeProvider, PipelineConfig,
        QueryPipeline, SearchService,
    };
    use crikey_core::{Generation, PluginId};

    include!("support/native_command_fixture.rs");

    pub(super) fn fill(search: &mut SearchService) {
        let (_scratch, _pipeline, mut provider, owner) = setup("capacity");
        provider
            .request_catalog_build(&owner, 1, Generation::ZERO)
            .unwrap();
        let CatalogBuildResult::Complete(catalog) = complete(&mut provider) else {
            panic!("native capacity catalog must complete");
        };
        catalog.publish(search).unwrap();
        let commands = snapshot(&provider, &owner);
        assert_eq!(commands.declarations.len(), 6000);
        search.intake_native_commands(&commands).unwrap();
    }
}

fn action_search(
    driver: &ModernDriver,
    search: &mut crikey_app::SearchService,
) -> std::sync::Arc<dyn crikey_app::PluginActionExecutor> {
    let endpoint = driver.action_executor();
    let mut router = crikey_app::PluginActionRouter::default();
    router.register(driver.plugins(), endpoint.clone()).unwrap();
    search.set_plugin_action_router(std::sync::Arc::new(router));
    endpoint
}

fn invoke_and_complete(
    search: &crikey_app::SearchService,
    endpoint: &dyn crikey_app::PluginActionExecutor,
    reference: &crikey_core::command::CommandRef,
    argument: Option<&str>,
) {
    let crikey_app::CommandSubmission::Action { receipt, .. } = search
        .invoke_command(reference, argument, search.command_snapshot().revision)
        .unwrap()
    else {
        panic!("plugin command must enter real action admission");
    };
    let crikey_app::ActionSubmission::Pending(request_id) = receipt.submission else {
        panic!("plugin action must be queued");
    };
    let mut completions = Vec::new();
    wait_for(|| {
        completions.extend(endpoint.poll_plugin_actions());
        !completions.is_empty()
    });
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].request_id, request_id);
    assert_eq!(
        completions[0].outcome.as_ref().unwrap(),
        &crikey_app::ActionEffect::Completed
    );
}

const EXECUTE: &str = r#"
    def execute(self, item, action_id, argument):
        assert item.stable_id == 'installed' and item.target == 'target'
        assert action_id == 'run' and argument is None
        record('execute-canonical')
"#;

const READY: &str = r#"
    def commands(self):
        assert self.catalog_built, 'must use the actual catalog producer'
        record('commands')
        return [Command(command_id='durable', label='Explicit label', item_id='installed', action_id='run')]
"#;

const FALLBACK_PROVIDER: &str = r#"
    def build_catalog(self):
        record('catalog')
        return [Item(stable_id='installed', label='Literal fallback', target='target',
                     argument_policy='required',
                     actions=[Action(action_id='run', label='Run', execution_policy='plugin')])]

    def commands(self):
        record('commands')
        return [Command(command_id='fallback', label='Literal fallback', item_id='installed',
                        action_id='run', argument_policy='required')]

    def suggest(self, query, context):
        pass

    def execute(self, item, action_id, argument):
        assert item.stable_id == 'installed' and item.target == 'target'
        assert action_id == 'run' and argument is not None
        record('execute-fallback:' + argument)
"#;

fn fallback_search() -> crikey_app::SearchService {
    let mut search = crikey_app::SearchService::new(crikey_app::App::new());
    for stage in [
        crikey_app::StartupStage::WindowAndHotkey,
        crikey_app::StartupStage::PersistedCatalog,
        crikey_app::StartupStage::AcceptQueries,
    ] {
        search.complete_stage(stage).unwrap();
    }
    search
}

fn publish_fallback(
    provider: &mut ModernProvider,
    search: &mut crikey_app::SearchService,
) -> crikey_core::command::CommandRef {
    let owner = PluginId("modern.a".into());
    provider
        .request_catalog_build(&owner, 1, Generation::ZERO)
        .unwrap();
    let CatalogBuildResult::Complete(catalog) = drain(provider) else {
        panic!("fallback command catalog must complete");
    };
    catalog.publish(search).unwrap();
    let commands = provider.command_snapshot();
    let reference = commands.owners[&owner].declarations[0].reference.clone();
    search.intake_modern_commands(&commands).unwrap();
    let mut preferences = (*search.command_preferences_snapshot()).clone();
    preferences.revision += 1;
    preferences.preferences.fallbacks = vec![reference.clone()];
    search.publish_command_preferences(std::sync::Arc::new(preferences));
    reference
}

#[test]
fn modern_guest_failure_blocks_fallback_and_same_worker_can_successfully_answer_empty() {
    use crikey_app::{CommandCompositionContext, OrdinaryProviderState};
    use crikey_ui::ActionTarget;

    let failing = r#"
    def suggest(self, query, context):
        record('query:' + query.text)
        if query.text == 'failed-request':
            raise RuntimeError('recoverable guest suggestion failure')
"#;
    let (fixture, mut provider, pipeline) =
        Fixture::load_packages(&[("a", FALLBACK_PROVIDER), ("b", failing)]);
    let mut search = fallback_search();
    let reference = publish_fallback(&mut provider, &mut search);
    let driver = ModernDriver::spawn(provider, pipeline, |_| {});
    let endpoint = action_search(&driver, &mut search);
    let mut absent_pipeline = QueryPipeline::new(PipelineConfig::default());
    let mut absent = crikey_app::NativeProvider::load(&mut absent_pipeline, &[], &DisabledPlugins::default());
    for (now, query, expected) in [
        (0, "failed-request", OrdinaryProviderState::Failed),
        (1000, "empty-request", OrdinaryProviderState::Empty),
    ] {
        let generation = search.submit_query(query).unwrap();
        assert!(search.results().is_empty());
        driver.submit(generation, query, now, Vec::new(), false, 0);
        let mut summary = None;
        wait_for(|| {
            summary = driver.ordinary_search_summary(1).filter(|summary| {
                summary.generation == generation
                    && summary
                        .providers
                        .iter()
                        .all(|provider| provider.state != OrdinaryProviderState::Pending)
            });
            summary.is_some()
        });
        let summary = summary.unwrap();
        assert_eq!(summary.providers.len(), 2);
        assert_eq!(
            summary
                .providers
                .iter()
                .find(|provider| provider.plugin.0 == "modern.b")
                .unwrap()
                .state,
            expected
        );
        let _ = absent.drive_query(&mut absent_pipeline, query, now);
        let absent_summary = absent_pipeline.ordinary_search_summary(1);
        assert!(absent_summary.providers.is_empty());
        let fallback = fallback_from_search(&search, query, &[summary, absent_summary]);
        let mut context = CommandCompositionContext::root(generation, query);
        context.fallback = Some(&fallback);
        let rows = search.compose_command_rows(context);
        if expected == OrdinaryProviderState::Failed {
            assert!(!fallback.eligible());
            assert!(rows.is_empty());
        } else {
            assert!(fallback.eligible());
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].target, ActionTarget::Command(reference.clone()));
            invoke_and_complete(&search, endpoint.as_ref(), &reference, Some(query));
        }
    }
    let events = fs::read_to_string(fixture.root.join("plugins/b/events")).unwrap();
    let queries: Vec<_> = events.lines().filter(|line| line.starts_with("query:")).collect();
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0].rsplit(':').next(), queries[1].rsplit(':').next());
}

#[test]
fn applicable_catalog_busy_owner_blocks_fallback_until_a_successful_fresh_query() {
    use crikey_app::{CommandCompositionContext, OrdinaryProviderState};
    use crikey_ui::ActionTarget;

    let gated = r#"
    def build_catalog(self):
        (ROOT / 'catalog-entered').touch()
        deadline = time.monotonic() + 20
        while not (ROOT / 'catalog-release').exists():
            if time.monotonic() > deadline:
                raise RuntimeError('test release not delivered')
            time.sleep(0.001)
        return []

    def suggest(self, query, context):
        record('suggest')
"#;
    let (fixture, mut provider, mut pipeline) =
        Fixture::load_packages(&[("a", FALLBACK_PROVIDER), ("b", gated)]);
    let mut search = fallback_search();
    let reference = publish_fallback(&mut provider, &mut search);
    let busy = PluginId("modern.b".into());
    provider
        .request_catalog_build(&busy, 1, Generation::ZERO)
        .unwrap();
    let busy_root = fixture.root.join("plugins/b");
    wait_for(|| busy_root.join("catalog-entered").exists());

    let query = "busy-request";
    let generation = search.submit_query(query).unwrap();
    assert!(search.results().is_empty());
    provider.drive_query(&mut pipeline, query, 0).unwrap();
    let summary = pipeline.ordinary_search_summary(1);
    assert_eq!(summary.generation, generation);
    assert_eq!(
        summary
            .providers
            .iter()
            .find(|provider| provider.plugin == busy)
            .unwrap()
            .state,
        OrdinaryProviderState::Failed
    );
    let fallback = fallback_from_search(&search, query, &[summary]);
    assert!(!fallback.eligible());
    let mut context = CommandCompositionContext::root(generation, query);
    context.fallback = Some(&fallback);
    assert!(search.compose_command_rows(context).is_empty());
    let events = fs::read_to_string(busy_root.join("events")).unwrap();
    assert!(!events.lines().any(|line| line.starts_with("suggest:")));

    fs::write(busy_root.join("catalog-release"), "").unwrap();
    let CatalogBuildResult::Complete(catalog) = drain(&mut provider) else {
        panic!("released catalog must complete");
    };
    catalog.publish(&mut search).unwrap();
    search
        .intake_modern_commands(&provider.command_snapshot())
        .unwrap();
    // Catalog completion cannot turn the refused query into successful Empty.
    let still_failed = fallback_from_search(&search, query, &[pipeline.ordinary_search_summary(1)]);
    assert!(!still_failed.eligible());

    let generation = search.submit_query(query).unwrap();
    provider.drive_query(&mut pipeline, query, 1000).unwrap();
    let summary = pipeline.ordinary_search_summary(1);
    assert_eq!(summary.generation, generation);
    assert!(summary
        .providers
        .iter()
        .all(|provider| provider.state == OrdinaryProviderState::Empty));
    let fallback = fallback_from_search(&search, query, &[summary]);
    assert!(fallback.eligible());
    let mut context = CommandCompositionContext::root(generation, query);
    context.fallback = Some(&fallback);
    let rows = search.compose_command_rows(context);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].target, ActionTarget::Command(reference));
    let events = fs::read_to_string(busy_root.join("events")).unwrap();
    assert_eq!(
        events.lines().filter(|line| line.starts_with("suggest:")).count(),
        1
    );
}

#[test]
fn mixed_runtime_capacity_refuses_only_exact_owner_and_does_not_republish_siblings() {
    use crikey_app::{App, CommandCompositionContext, ModernCommandSnapshot, RegistryError, SearchService};
    use crikey_core::command::CommandRef;
    use std::sync::Arc;

    let large = r#"
    def commands(self):
        return [Command(command_id='c' + str(index), label='C', item_id='installed',
                        action_id='run') for index in range(4000)]
"#;
    let sibling = format!("{READY}\n{EXECUTE}");
    let (fixture, mut provider, pipeline) =
        Fixture::load_packages(&[("a", large), ("b", &sibling), ("c", &sibling)]);
    let a = PluginId("modern.a".into());
    let b = PluginId("modern.b".into());
    let c = PluginId("modern.c".into());
    let mut search = SearchService::new(App::new());
    native_capacity::fill(&mut search);
    // Establish a sibling before the rejected owner, so both retention and
    // admission after the failure are observable in the same complete snapshot.
    for owner in [&c, &a, &b] {
        provider
            .request_catalog_build(owner, 1, Generation::ZERO)
            .unwrap();
        let CatalogBuildResult::Complete(catalog) = drain(&mut provider) else {
            panic!("ordinary catalogs remain valid under command capacity pressure");
        };
        catalog.publish(&mut search).unwrap();
        if owner == &c {
            search
                .intake_modern_commands(&provider.command_snapshot())
                .unwrap();
        }
    }
    let installed = provider.command_snapshot();
    assert_eq!(installed.owners[&a].declarations.len(), 4000);
    let sibling_ref = installed.owners[&b].declarations[0].reference.clone();
    let retained_ref = installed.owners[&c].declarations[0].reference.clone();
    let retained_epoch = search.command_snapshot().commands[&retained_ref].incarnation;
    assert_eq!(
        search.intake_modern_commands(&installed),
        Err(RegistryError::Limit)
    );
    let refused = CommandRef {
        provider_id: a.clone(),
        command_id: "c0".into(),
    };
    assert!(!search.command_snapshot().commands.contains_key(&refused));
    assert_eq!(search.command_snapshot().commands.len(), 6003);
    assert_eq!(
        search.command_snapshot().commands[&retained_ref].incarnation,
        retained_epoch
    );

    let mut preferences = (*search.command_preferences_snapshot()).clone();
    preferences.revision += 1;
    preferences.preferences.favorites = vec![refused.clone()];
    search.publish_command_preferences(Arc::new(preferences));
    let mut home = CommandCompositionContext::root(Generation::ZERO, "");
    home.compact = false;
    let rows = search.compose_command_rows(home);
    let state = rows[0].command_state.as_ref().unwrap();
    assert!(!state.available);
    assert!(rows[0].source.is_none());
    let reason = state.unavailable_reason.as_deref().unwrap();
    assert!(reason.contains("modern.a") && reason.contains("Limit"));

    let revision = search.command_snapshot().revision;
    search.intake_modern_commands(&installed).unwrap();
    let next = ModernCommandSnapshot {
        revision: installed.revision + 1,
        owners: installed.owners.clone(),
    };
    search.intake_modern_commands(&next).unwrap();
    assert_eq!(search.command_snapshot().revision, revision);
    let driver = ModernDriver::spawn(provider, pipeline, |_| {});
    let endpoint = action_search(&driver, &mut search);
    assert!(matches!(
        search.invoke_command(&refused, None, revision),
        Err(crikey_app::CommandInvokeError::Unavailable)
    ));
    invoke_and_complete(&search, endpoint.as_ref(), &sibling_ref, None);
    invoke_and_complete(&search, endpoint.as_ref(), &retained_ref, None);
    for id in ["b", "c"] {
        let events = fs::read_to_string(fixture.root.join("plugins").join(id).join("events")).unwrap();
        assert_eq!(
            events
                .lines()
                .filter(|line| line.starts_with("execute-canonical:"))
                .count(),
            1
        );
    }

    // Revocations later in key order must also survive the same refusal.
    let mut withdrawn = next;
    withdrawn.revision += 1;
    let mut retry = (*withdrawn.owners[&a]).clone();
    retry.request_id += 1;
    withdrawn.owners.insert(a, Arc::new(retry));
    let mut terminal = (*withdrawn.owners[&c]).clone();
    terminal.status = crikey_app::ModernCommandStatus::Unavailable;
    terminal.declarations.clear();
    withdrawn.owners.insert(c, Arc::new(terminal));
    assert_eq!(
        search.intake_modern_commands(&withdrawn),
        Err(RegistryError::Limit)
    );
    assert!(matches!(
        search.invoke_command(&retained_ref, None, search.command_snapshot().revision),
        Err(crikey_app::CommandInvokeError::Unavailable)
    ));
    invoke_and_complete(&search, endpoint.as_ref(), &sibling_ref, None);
}

#[test]
fn live_policy_resume_restores_exact_source_without_new_provider_publication() {
    use crikey_app::{App, CommandInvokeError, SearchService};

    let callback = format!("{READY}\n{EXECUTE}");
    let (fixture, mut provider, pipeline) = Fixture::load(&callback);
    provider
        .request_catalog_build(&owner(), 9, Generation::ZERO)
        .unwrap();
    let CatalogBuildResult::Complete(catalog) = drain(&mut provider) else {
        panic!("catalog must complete");
    };
    let mut search = SearchService::new(App::new());
    catalog.publish(&mut search).unwrap();
    let installed = provider.command_snapshot();
    search.intake_modern_commands(&installed).unwrap();
    let reference = installed.owners[&owner()].declarations[0].reference.clone();
    let driver = ModernDriver::spawn(provider, pipeline, |_| {});
    let endpoint = action_search(&driver, &mut search);
    let queued_revision = search.command_snapshot().revision;
    search.set_command_owner_enabled(&owner(), false).unwrap();
    let disabled_revision = search.command_snapshot().revision;
    search.set_command_owner_enabled(&owner(), false).unwrap();
    assert_eq!(search.command_snapshot().revision, disabled_revision);
    assert!(matches!(
        search.invoke_command(&reference, None, queued_revision),
        Err(CommandInvokeError::Stale { .. })
    ));
    assert!(matches!(
        search.invoke_command(&reference, None, disabled_revision),
        Err(CommandInvokeError::Unavailable)
    ));
    assert!(!fixture
        .events()
        .lines()
        .any(|line| line.starts_with("execute-canonical:")));

    // This is the live reload edge, not another catalog build or hot-load.
    search.set_command_owner_enabled(&owner(), true).unwrap();
    assert!(driver.command_changes_since(installed.revision).is_none());
    search.intake_modern_commands(&installed).unwrap();
    assert!(matches!(
        search.invoke_command(&reference, None, queued_revision),
        Err(CommandInvokeError::Stale { .. })
    ));
    invoke_and_complete(&search, endpoint.as_ref(), &reference, None);
    let events = fixture.events();
    assert_eq!(
        events.lines().filter(|line| line.starts_with("catalog:")).count(),
        1
    );
    assert_eq!(
        events
            .lines()
            .filter(|line| line.starts_with("commands:"))
            .count(),
        1
    );
    assert_eq!(
        events
            .lines()
            .filter(|line| line.starts_with("execute-canonical:"))
            .count(),
        1
    );

    // Package-offline withdrawal is irreversible without fresh admission.
    search.withdraw_command_catalog(&owner()).unwrap();
    search.set_command_owner_enabled(&owner(), false).unwrap();
    search.set_command_owner_enabled(&owner(), true).unwrap();
    search.intake_modern_commands(&installed).unwrap();
    let mut unrelated_revision = (*installed).clone();
    unrelated_revision.revision += 1;
    search.intake_modern_commands(&unrelated_revision).unwrap();
    assert!(matches!(
        search.invoke_command(&reference, None, search.command_snapshot().revision),
        Err(CommandInvokeError::Unavailable)
    ));
}

#[test]
fn permanent_modern_withdrawal_removes_rows_but_accepts_fresh_source_without_churning_siblings() {
    use crikey_app::{App, CommandCompositionContext, CommandInvokeError, SearchService};
    use crikey_ui::ActionTarget;

    for ready_first in [false, true] {
        let callback = format!("{READY}\n{EXECUTE}");
        let (fixture, mut provider, pipeline) =
            Fixture::load_packages(&[("fixture", &callback), ("sibling", &callback)]);
        let sibling = PluginId("modern.sibling".into());
        let mut search = SearchService::new(App::new());
        for stage in [
            crikey_app::StartupStage::WindowAndHotkey,
            crikey_app::StartupStage::PersistedCatalog,
            crikey_app::StartupStage::AcceptQueries,
        ] {
            search.complete_stage(stage).unwrap();
        }
        let mut original_catalog = None;
        for current in [&owner(), &sibling] {
            provider
                .request_catalog_build(current, 1, Generation::ZERO)
                .unwrap();
            let CatalogBuildResult::Complete(catalog) = drain(&mut provider) else {
                panic!("initial real catalog must complete");
            };
            if current == &owner() {
                original_catalog = Some((catalog.instance, catalog.generation, catalog.items.clone()));
            }
            catalog.publish(&mut search).unwrap();
        }
        let original_catalog = original_catalog.expect("original owner must publish an SDK catalog");
        let installed = provider.command_snapshot();
        search.intake_modern_commands(&installed).unwrap();
        let reference = installed.owners[&owner()].declarations[0].reference.clone();
        let sibling_ref = installed.owners[&sibling].declarations[0].reference.clone();
        let label = installed.owners[&owner()].declarations[0].label.clone();
        let sibling_epoch = search.command_snapshot().commands[&sibling_ref].incarnation;
        let mut preferences = (*search.command_preferences_snapshot()).clone();
        preferences.revision += 1;
        preferences.preferences.favorites = vec![sibling_ref.clone()];
        search.publish_command_preferences(std::sync::Arc::new(preferences));
        let old_revision = search.command_snapshot().revision;
        let mut query_generation = search.submit_query(&label).unwrap();
        assert!(search
            .compose_command_rows(CommandCompositionContext::root(query_generation, &label))
            .iter()
            .any(|row| row.target == ActionTarget::Command(reference.clone())));

        search.revoke_runtime_owners(&[owner()]).unwrap();
        let withdrawn_revision = search.command_snapshot().revision;
        assert!(!search.command_snapshot().commands.contains_key(&reference));
        assert!(search
            .command_management_rows()
            .iter()
            .all(|row| row.target != ActionTarget::Command(reference.clone())));
        let mut home = CommandCompositionContext::root(query_generation, "");
        home.compact = false;
        let saved = search.compose_command_rows(home);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].target, ActionTarget::Command(sibling_ref.clone()));
        assert!(saved[0].command_state.as_ref().unwrap().available);
        assert_eq!(saved[0].command_state.as_ref().unwrap().favorite, Some(0));

        search.set_command_owner_enabled(&owner(), true).unwrap();
        // Restore the original canonical SDK items before any stale delivery:
        // absence must depend on retained source guards, not a missing target.
        search
            .replace_catalog(&owner(), original_catalog.0, original_catalog.2.clone())
            .unwrap();
        search
            .accept_command_catalog(&owner(), original_catalog.0, original_catalog.1)
            .unwrap();
        let ExecutableTarget::Item { item_id, action_id } =
            &installed.owners[&owner()].declarations[0].executable_target
        else {
            panic!("real modern declaration must target its canonical item");
        };
        let original = original_catalog
            .2
            .iter()
            .find(|item| &item.stable_id == item_id)
            .unwrap();
        search.submit_query(&original.label).unwrap();
        let canonical = search
            .results()
            .iter()
            .find(|hit| hit.item.plugin_id == owner() && &hit.item.stable_id == item_id)
            .expect("old canonical target must actually be present before replay");
        assert_eq!(canonical.item.label, original.label);
        assert_eq!(canonical.item.target, original.target);
        assert!(canonical
            .item
            .actions
            .iter()
            .any(|action| Some(&action.action_id) == action_id.as_ref()));
        query_generation = search.submit_query(&label).unwrap();
        search.intake_modern_commands(&installed).unwrap();
        assert_eq!(search.command_snapshot().revision, withdrawn_revision);
        assert!(search
            .command_management_rows()
            .iter()
            .all(|row| row.target != ActionTarget::Command(reference.clone())));
        assert!(!search.command_snapshot().commands.contains_key(&reference));
        assert_eq!(
            search.command_snapshot().commands[&sibling_ref].incarnation,
            sibling_epoch
        );
        assert!(matches!(
            search.invoke_command(&reference, None, old_revision),
            Err(CommandInvokeError::Stale { .. })
        ));
        assert!(matches!(
            search.invoke_command(&reference, None, withdrawn_revision),
            Err(CommandInvokeError::Unavailable)
        ));
        let rows = search.compose_command_rows(CommandCompositionContext::root(query_generation, &label));
        assert!(rows
            .iter()
            .all(|row| row.target != ActionTarget::Command(reference.clone())));
        assert!(rows
            .iter()
            .any(|row| row.target == ActionTarget::Command(sibling_ref.clone())));

        // A genuine unrelated provider publication advances the complete census
        // while retaining exactly the old withdrawn owner's Ready record.
        let fresh_generation = Generation::from_raw(2);
        provider
            .request_catalog_build(&sibling, 2, fresh_generation)
            .unwrap();
        let CatalogBuildResult::Complete(catalog) = drain(&mut provider) else {
            panic!("real sibling catalog must complete");
        };
        catalog.publish(&mut search).unwrap();
        let unrelated = provider.command_snapshot();
        assert!(unrelated.revision > installed.revision);
        assert!(std::sync::Arc::ptr_eq(
            &installed.owners[&owner()],
            &unrelated.owners[&owner()]
        ));
        search.submit_query(&original.label).unwrap();
        assert!(search.results().iter().any(|hit| {
            hit.item.plugin_id == owner()
                && &hit.item.stable_id == item_id
                && hit.item.target == original.target
                && hit
                    .item
                    .actions
                    .iter()
                    .any(|action| Some(&action.action_id) == action_id.as_ref())
        }));
        query_generation = search.submit_query(&label).unwrap();
        search.intake_modern_commands(&unrelated).unwrap();
        search.set_command_owner_enabled(&owner(), false).unwrap();
        search.set_command_owner_enabled(&owner(), true).unwrap();
        assert!(!search.command_snapshot().commands.contains_key(&reference));
        assert!(search
            .compose_command_rows(CommandCompositionContext::root(query_generation, &label))
            .iter()
            .all(|row| row.target != ActionTarget::Command(reference.clone())));

        provider
            .request_catalog_build(&owner(), 2, fresh_generation)
            .unwrap();
        let CatalogBuildResult::Complete(catalog) = drain(&mut provider) else {
            panic!("fresh withdrawn-owner catalog must complete");
        };
        let fresh = provider.command_snapshot();
        assert!(fresh.owners[&owner()].request_id > installed.owners[&owner()].request_id);
        if ready_first {
            search.intake_modern_commands(&fresh).unwrap();
            assert!(!search.command_snapshot().commands.contains_key(&reference));
        }
        catalog.publish(&mut search).unwrap();
        search.intake_modern_commands(&fresh).unwrap();
        let admitted_revision = search.command_snapshot().revision;
        search.intake_modern_commands(&installed).unwrap();
        assert_eq!(search.command_snapshot().revision, admitted_revision);
        query_generation = search.submit_query(&label).unwrap();
        let rows = search.compose_command_rows(CommandCompositionContext::root(query_generation, &label));
        let row = rows
            .iter()
            .find(|row| row.target == ActionTarget::Command(reference.clone()))
            .unwrap();
        assert!(row.source.is_some());
        assert!(row.command_state.as_ref().unwrap().available);
        let driver = ModernDriver::spawn(provider, pipeline, |_| {});
        let endpoint = action_search(&driver, &mut search);
        invoke_and_complete(&search, endpoint.as_ref(), &reference, None);
        invoke_and_complete(&search, endpoint.as_ref(), &sibling_ref, None);
        assert_eq!(
            fixture
                .events()
                .lines()
                .filter(|line| line.starts_with("execute-canonical:"))
                .count(),
            1
        );
        let sibling_events = fs::read_to_string(fixture.root.join("plugins/sibling/events")).unwrap();
        assert_eq!(
            sibling_events
                .lines()
                .filter(|line| line.starts_with("execute-canonical:"))
                .count(),
            1
        );
    }
}

#[test]
fn policy_resume_revalidates_canonical_items_and_observes_source_invalidation() {
    use crikey_app::{App, CommandInvokeError, SearchService};

    let callback = format!("{READY}\n{EXECUTE}");
    let (fixture, mut provider, pipeline) = Fixture::load(&callback);
    provider
        .request_catalog_build(&owner(), 1, Generation::ZERO)
        .unwrap();
    let CatalogBuildResult::Complete(catalog) = drain(&mut provider) else {
        panic!("catalog must complete");
    };
    let installed = provider.command_snapshot();
    let source = &installed.owners[&owner()];
    let reference = source.declarations[0].reference.clone();
    let driver = ModernDriver::spawn(provider, pipeline, |_| {});
    for invalidate_source in [false, true] {
        let mut search = SearchService::new(App::new());
        search
            .replace_catalog(&owner(), 1, catalog.items.clone())
            .unwrap();
        search
            .accept_command_catalog(&owner(), 1, Generation::ZERO)
            .unwrap();
        search.intake_modern_commands(&installed).unwrap();
        let _endpoint = action_search(&driver, &mut search);
        search.set_command_owner_enabled(&owner(), false).unwrap();
        if invalidate_source {
            assert!(driver.invalidate_command_source(&owner(), source.request_id));
            search.intake_modern_commands(&driver.command_snapshot()).unwrap();
        } else {
            // A current catalog can no longer contain the declared action.
            // Re-enabling policy is not permission to reuse the frozen old item.
            let mut changed = catalog.items.clone();
            changed[0].actions.retain(|action| action.action_id.0 != "run");
            search.replace_catalog(&owner(), 1, changed).unwrap();
            search
                .accept_command_catalog(&owner(), 1, Generation::ZERO)
                .unwrap();
        }
        search.set_command_owner_enabled(&owner(), true).unwrap();
        assert!(matches!(
            search.invoke_command(&reference, None, search.command_snapshot().revision),
            Err(CommandInvokeError::Unavailable)
        ));
    }
    assert!(!fixture
        .events()
        .lines()
        .any(|line| line.starts_with("execute-canonical:")));
}

#[test]
fn policy_enable_cannot_hotload_an_owner_excluded_at_startup() {
    use crikey_app::{App, CommandInvokeError, SearchService};
    use crikey_core::command::CommandRef;

    let disabled = DisabledPlugins::from_ids([owner().0]);
    let (fixture, provider, pipeline) = Fixture::load_packages_with_policy(&[("fixture", READY)], &disabled);
    assert!(!fixture.marker("events").exists());
    let driver = ModernDriver::spawn(provider, pipeline, |_| {});
    let mut search = SearchService::new(App::new());
    search.set_command_owner_enabled(&owner(), false).unwrap();
    search.set_command_owner_enabled(&owner(), true).unwrap();
    search.intake_modern_commands(&driver.command_snapshot()).unwrap();
    let reference = CommandRef {
        provider_id: owner(),
        command_id: "durable".into(),
    };
    assert!(matches!(
        search.invoke_command(&reference, None, search.command_snapshot().revision),
        Err(CommandInvokeError::Unavailable)
    ));
    assert!(driver.plugins().is_empty());
    assert!(driver.command_snapshot().owners.is_empty());
    assert!(!fixture.marker("events").exists());
}

#[test]
fn negotiated_declarations_use_catalog_producer_and_survive_healthy_static_release() {
    let (fixture, mut provider, pipeline) = Fixture::load(READY);
    let initial = provider.command_snapshot();
    let request = build(&mut provider, 7);
    let installed = provider.command_snapshot();
    let source = &installed.owners[&owner()];
    assert_eq!(format!("{:?}", source.status), "Ready");
    assert_eq!(source.request_id, request);
    assert_eq!(source.instance, 7);
    assert_eq!(source.generation, Generation::ZERO);
    assert_ne!(source.incarnation, 0);
    let command = &source.declarations[0];
    assert_eq!(command.reference.provider_id, owner());
    assert_eq!(command.reference.command_id, "durable");
    assert_eq!(command.label, "Explicit label");
    assert_eq!(command.availability, CommandAvailability::Available);
    assert!(
        matches!(&command.executable_target, ExecutableTarget::Item { item_id, action_id: Some(action) } if item_id.0 == "installed" && action.0 == "run")
    );
    assert!(
        initial.owners.is_empty(),
        "previous snapshots must stay immutable"
    );
    assert!(provider.command_changes_since(installed.revision).is_none());
    assert_eq!(
        provider.command_changes_since(initial.revision).unwrap().revision,
        installed.revision
    );
    assert!(provider.failed_workers().is_empty());
    assert!(provider.dispatch_failures().is_empty());
    let events = fixture.events();
    let lines: Vec<_> = events.lines().collect();
    assert_eq!(
        lines.len(),
        4,
        "one child, one catalog, one commands callback and healthy release: {events}"
    );
    let pid = lines[0].split(':').nth(1).unwrap();
    assert!(lines.iter().all(|line| line.split(':').nth(1) == Some(pid)));
    assert!(
        lines[3].starts_with("stop:"),
        "static producer was released before publication"
    );
    let driver = ModernDriver::spawn(provider, pipeline, |_| {});
    assert_eq!(driver.command_snapshot().revision, installed.revision);
    assert!(driver.command_changes_since(installed.revision).is_none());
    assert!(driver.invalidate_command_source(&owner(), request));
    assert!(driver.command_snapshot().owners[&owner()].declarations.is_empty());
    assert_eq!(installed.owners[&owner()].declarations.len(), 1);
}

#[test]
fn asynchronous_and_empty_negotiated_declarations_are_supported() {
    for (callback, count) in [
        ("    async def commands(self):\n        assert self.catalog_built\n        return [Command(command_id='default', label='Default', item_id='installed')]\n", 1),
        ("    def commands(self):\n        return []\n", 0),
    ] {
        let (_fixture, mut provider, _pipeline) = Fixture::load(callback);
        build(&mut provider, 1);
        let snapshot = provider.command_snapshot();
        assert_eq!(format!("{:?}", snapshot.owners[&owner()].status), "Ready");
        assert_eq!(snapshot.owners[&owner()].declarations.len(), count);
    }
}

#[test]
fn unsupported_is_explicit_and_catalog_metadata_does_not_declare_commands() {
    let (_fixture, mut provider, _pipeline) = Fixture::load("");
    build(&mut provider, 1);
    let snapshot = provider.command_snapshot();
    assert_eq!(format!("{:?}", snapshot.owners[&owner()].status), "Unsupported");
    assert!(snapshot.owners[&owner()].declarations.is_empty());
    assert!(provider.failed_workers().is_empty());
    assert!(provider.dispatch_failures().is_empty());
}

#[test]
fn exact_catalog_target_action_and_argument_policy_are_required() {
    for (item, action, policy) in [
        ("transient", "None", "forbidden"),
        ("other-owner-item", "None", "forbidden"),
        ("installed", "'missing'", "forbidden"),
        ("installed", "'host'", "forbidden"),
        ("installed", "'wrong-category'", "forbidden"),
        ("installed", "'run'", "required"),
    ] {
        let callback = format!("    def commands(self):\n        return [Command(command_id='durable', label='Explicit', item_id='{item}', action_id={action}, argument_policy='{policy}')]\n");
        let (_fixture, mut provider, _pipeline) = Fixture::load(&callback);
        build(&mut provider, 1);
        let snapshot = provider.command_snapshot();
        let source = &snapshot.owners[&owner()];
        assert!(
            format!("{:?}", source.status).starts_with("Invalid("),
            "{:?}",
            source.status
        );
        assert!(source.declarations.is_empty());
        assert!(
            provider.failed_workers().is_empty(),
            "invalid declarations do not invalidate ordinary catalog data"
        );
    }
}

#[test]
fn omitted_action_validates_primary_but_preserves_actionless_plugin_callbacks() {
    for (actions, available) in [
        ("[Action(action_id='host', label='Host')]", false),
        ("[Action(action_id='run', label='Run', execution_policy='plugin', applicable_categories=('url',))]", false),
        ("[Action(action_id='run', label='Run', execution_policy='plugin'), Action(action_id='run', label='Duplicate', execution_policy='plugin')]", false),
        ("[Action(action_id='run', label='Run', execution_policy='plugin'), Action(action_id='host', label='Host')]", true),
        ("[]", true),
    ] {
        let callback = format!(r#"
    def build_catalog(self):
        record('catalog')
        return [Item(stable_id='installed', label='Catalog item', target='target', actions={actions})]

    def commands(self):
        return [Command(command_id='default', label='Default', item_id='installed')]
"#);
        let (_fixture, mut provider, _pipeline) = Fixture::load(&callback);
        build(&mut provider, 1);
        let snapshot = provider.command_snapshot();
        let source = &snapshot.owners[&owner()];
        if available {
            assert_eq!(format!("{:?}", source.status), "Ready");
            assert!(matches!(&source.declarations[0].executable_target,
                ExecutableTarget::Item { action_id: None, .. }));
        } else {
            assert!(format!("{:?}", source.status).starts_with("Invalid("));
            assert!(source.declarations.is_empty());
        }
        assert!(provider.failed_workers().is_empty());
    }
}

#[test]
fn repeated_target_discovery_and_invocation_reject_any_duplicate_action_id() {
    for (duplicate, expected_count) in [("none", 32), ("run", 0), ("unused", 0)] {
        let callback = format!(
            r#"
    def build_catalog(self):
        record('catalog')
        actions = [Action(action_id='run', label='Run', execution_policy='plugin'),
                   Action(action_id='unused', label='Unused', execution_policy='plugin')]
        if '{duplicate}' != 'none':
            actions.append(Action(action_id='{duplicate}', label='Duplicate', execution_policy='plugin'))
        return [Item(stable_id='installed', label='Catalog item', target='target', actions=actions)]

    def commands(self):
        return [Command(command_id='durable-' + str(index), label='Explicit ' + str(index),
                        item_id='installed', action_id='run') for index in range(32)]

    def execute(self, item, action_id, argument):
        assert item.stable_id == 'installed' and action_id == 'run' and argument is None
        written = (ROOT / 'executed').write_text('installed:run', encoding='utf-8')
        assert written == len('installed:run')
"#
        );
        let (fixture, mut provider, pipeline) = Fixture::load(&callback);
        provider
            .request_catalog_build(&owner(), 1, Generation::ZERO)
            .unwrap();
        let CatalogBuildResult::Complete(catalog) = drain(&mut provider) else {
            panic!("duplicate command actions must not discard the ordinary catalog");
        };
        assert_eq!(catalog.items.len(), 1);
        assert_eq!(catalog.items[0].stable_id.0, "installed");
        let snapshot = provider.command_snapshot();
        let source = &snapshot.owners[&owner()];
        if expected_count == 0 {
            assert!(format!("{:?}", source.status).starts_with("Invalid("));
        } else {
            assert_eq!(format!("{:?}", source.status), "Ready");
        }
        assert_eq!(source.declarations.len(), expected_count);
        assert!(provider.failed_workers().is_empty());
        let declaration = source.declarations.first().cloned().unwrap_or_else(|| {
            crikey_core::command::CommandDeclaration {
                reference: crikey_core::command::CommandRef {
                    provider_id: owner(),
                    command_id: "durable-0".into(),
                },
                label: "Explicit 0".into(),
                executable_target: ExecutableTarget::Item {
                    item_id: crikey_core::ItemId("installed".into()),
                    action_id: Some(crikey_core::ActionId("run".into())),
                },
                availability: CommandAvailability::Available,
                argument_policy: crikey_core::ArgumentPolicy::Forbidden,
            }
        });
        let pinned_source = crikey_app::DeclaredCommandSource {
            instance: source.instance,
            generation: source.generation,
            producer: source.incarnation,
            publication: source.request_id,
        };
        let driver = ModernDriver::spawn(provider, pipeline, |_| {});
        let endpoint = driver.action_executor();
        let submission = endpoint.submit_declared_command_with_receipt(&declaration, &pinned_source, None);
        if expected_count != 0 {
            let receipt = submission.expect("a discovered valid target must pass canonical admission");
            let mut completion = None;
            wait_for(|| {
                completion = endpoint.poll_plugin_actions().into_iter().next();
                completion.is_some()
            });
            let completion = completion.unwrap();
            assert_eq!(completion.request_id, receipt.request_id);
            assert_eq!(completion.outcome.unwrap(), crikey_app::ActionEffect::Completed);
            assert_eq!(
                fs::read_to_string(fixture.marker("executed")).unwrap(),
                "installed:run"
            );
        } else {
            assert!(
                submission.is_err(),
                "invalid discovery cannot be revived by a forged declaration: {duplicate}"
            );
            assert!(endpoint.poll_plugin_actions().is_empty());
            assert!(!fixture.marker("executed").exists());
        }
    }
}

#[test]
fn command_errors_do_not_discard_successful_ordinary_catalogs() {
    for callback in [
        "    def commands(self):\n        raise RuntimeError('callback failed')\n",
        "    def commands(self):\n        return [Command(command_id='duplicate', label='One', item_id='installed'), Command(command_id='duplicate', label='Two', item_id='installed')]\n",
    ] {
        let (_fixture, mut provider, _pipeline) = Fixture::load(callback);
        build(&mut provider, 1);
        let snapshot = provider.command_snapshot();
        let source = &snapshot.owners[&owner()];
        assert!(format!("{:?}", source.status).starts_with("Failed("));
        assert!(source.declarations.is_empty());
        assert!(provider.failed_workers().is_empty());
        assert!(provider.dispatch_failures().is_empty());
    }
}

#[test]
fn hostile_wire_authority_fields_are_rejected_without_losing_catalog_rows() {
    let callback = r#"
    def commands(self):
        import json
        import sys
        worker = sys.modules['__main__']
        original = worker._emit_line
        def inject(line):
            frame = json.loads(line)
            if frame.get('kind') == 'commands_result':
                frame['declarations'][0]['provider_id'] = 'crikey.host'
                frame['declarations'][0]['availability'] = 'available'
                frame['declarations'][0]['executable_target'] = {'host': 'open-settings'}
                line = json.dumps(frame) + '\n'
            original(line)
        worker._emit_line = inject
        return [Command(command_id='spoof', label='Spoof', item_id='installed')]
"#;
    let (_fixture, mut provider, _pipeline) = Fixture::load(callback);
    build(&mut provider, 1);
    let snapshot = provider.command_snapshot();
    let source = &snapshot.owners[&owner()];
    assert!(format!("{:?}", source.status).starts_with("Failed("));
    assert!(source.declarations.is_empty());
}

#[test]
fn retired_inflight_source_cannot_publish_and_old_invalidation_cannot_revoke_new_source() {
    let callback = r#"
    def commands(self):
        (ROOT / 'entered').touch()
        deadline = time.monotonic() + 20
        while not (ROOT / 'release').exists():
            if time.monotonic() > deadline:
                raise RuntimeError('test release not delivered')
            time.sleep(0.001)
        return [Command(command_id='durable', label='Explicit', item_id='installed')]
"#;
    let (fixture, mut provider, _pipeline) = Fixture::load(callback);
    let old = provider
        .request_catalog_build(&owner(), 1, Generation::ZERO)
        .unwrap();
    wait_for(|| fixture.marker("entered").exists());
    assert!(
        provider
            .request_catalog_build(&owner(), 1, Generation::ZERO)
            .is_err(),
        "CatalogBusy must refuse a second producer"
    );
    assert!(provider.invalidate_command_source(&owner(), old));
    let retired_revision = provider.command_snapshot().revision;
    fs::write(fixture.marker("release"), "").unwrap();
    assert!(matches!(drain(&mut provider), CatalogBuildResult::Complete(_)));
    assert_eq!(
        provider.command_snapshot().revision,
        retired_revision,
        "late publication was rejected"
    );
    assert!(provider.command_snapshot().owners[&owner()]
        .declarations
        .is_empty());
    let new = build(&mut provider, 2);
    assert!(new > old);
    assert!(!provider.invalidate_command_source(&owner(), old));
    assert_eq!(provider.command_snapshot().owners[&owner()].declarations.len(), 1);
    assert!(
        provider
            .request_catalog_build(&owner(), 1, Generation::ZERO)
            .is_err(),
        "old catalog instance must not become a new command source"
    );
    assert_eq!(
        fixture
            .events()
            .lines()
            .filter(|line| line.starts_with("start:"))
            .count(),
        2,
        "one producer per accepted build, never a parallel replacement"
    );
}

#[test]
fn released_static_command_keeps_canonical_target_argument_and_source_authority() {
    let callback = format!(
        r#"{READY}

    def execute(self, item, action_id, argument):
        assert item.stable_id == 'installed'
        assert item.target == 'target'
        assert action_id == 'run' and argument is None
        record('execute-canonical')
"#
    );
    let (fixture, mut provider, pipeline) = Fixture::load(&callback);
    let publication = build(&mut provider, 9);
    let snapshot = provider.command_snapshot();
    let current = &snapshot.owners[&owner()];
    let declaration = current.declarations[0].clone();
    let source = crikey_app::DeclaredCommandSource {
        instance: current.instance,
        generation: current.generation,
        producer: current.incarnation,
        publication,
    };
    assert!(fixture.events().lines().any(|line| line.starts_with("stop:")));
    let driver = ModernDriver::spawn(provider, pipeline, |_| {});
    let endpoint = driver.action_executor();
    let receipt = endpoint
        .submit_declared_command_with_receipt(&declaration, &source, None)
        .unwrap();
    let mut completions = Vec::new();
    wait_for(|| {
        completions.extend(endpoint.poll_plugin_actions());
        !completions.is_empty()
    });
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].request_id, receipt.request_id);
    assert!(completions[0].outcome.is_ok());
    assert_eq!(
        fixture
            .events()
            .lines()
            .filter(|line| line.starts_with("execute-canonical:"))
            .count(),
        1
    );
    assert!(driver.invalidate_command_source(&owner(), publication));
    assert!(endpoint
        .submit_declared_command_with_receipt(&declaration, &source, None)
        .is_err());
    assert!(endpoint.poll_plugin_actions().is_empty());
}
