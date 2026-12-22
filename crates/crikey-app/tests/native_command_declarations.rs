//! Real SDK children exercise declaration intake independently of registry/UI composition.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};

use crikey_app::{CatalogBuildResult, DisabledPlugins, NativeProvider, PipelineConfig, QueryPipeline};
use crikey_app::{NativeCommandSnapshot, NativeCommandStatus};
use crikey_core::command::{CommandAvailability, ExecutableTarget};
use crikey_core::{Generation, PluginId};
use crikey_plugin_supervisor::BudgetKind;

include!("support/native_command_fixture.rs");
include!("support/command_fallback_evidence.rs");
mod catalog_assertions {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/native_catalog_assertion.rs"
    ));
}
use catalog_assertions::assert_catalog;
fn await_catalog_retirement(pipeline: &QueryPipeline, owner: &PluginId) {
    wait_for(|| {
        (pipeline
            .plugin_budget(owner)
            .unwrap()
            .in_flight(BudgetKind::Catalog)
            == 0)
            .then_some(())
    });
}

#[test]
fn native_guest_failure_blocks_fallback_and_same_worker_can_succeed_in_both_collection_paths() {
    use crikey_app::{
        App, CommandCompositionContext, NativeDriver, OrdinaryProviderState, SearchService, StartupStage,
    };
    use crikey_ui::ActionTarget;

    for collection_window in [Duration::from_secs(5), Duration::ZERO] {
        let (scratch, pipeline, mut provider, owner) =
            setup_with_collection_window("soft-fail", collection_window);
        provider
            .request_catalog_build(&owner, 1, Generation::ZERO)
            .unwrap();
        let CatalogBuildResult::Complete(catalog) = complete(&mut provider) else {
            panic!("fallback catalog must complete");
        };
        let mut search = SearchService::new(App::new());
        for stage in [
            StartupStage::WindowAndHotkey,
            StartupStage::PersistedCatalog,
            StartupStage::AcceptQueries,
        ] {
            search.complete_stage(stage).unwrap();
        }
        catalog.publish(&mut search).unwrap();
        let commands = snapshot(&provider, &owner);
        let reference = commands.declarations[0].reference.clone();
        search.intake_native_commands(&commands).unwrap();
        let mut preferences = (*search.command_preferences_snapshot()).clone();
        preferences.revision += 1;
        preferences.preferences.fallbacks = vec![reference.clone()];
        search.publish_command_preferences(Arc::new(preferences));
        let driver = NativeDriver::spawn(provider, pipeline, Box::new(|_| {}));

        // The genuinely absent runtime has an explicit empty provider census,
        // not an injected success for the applicable failing Native owner.
        let mut absent_pipeline = QueryPipeline::new(PipelineConfig::default());
        let mut absent = crikey_app::ModernProvider::load(
            &mut absent_pipeline,
            &[],
            None,
            scratch.0.join("absent-modern-cache"),
            &DisabledPlugins::default(),
        );
        for (now, query, expected) in [
            (0, "failed-request", OrdinaryProviderState::Failed),
            (1000, "empty-request", OrdinaryProviderState::Empty),
        ] {
            let generation = search.submit_query(query).unwrap();
            assert!(search.results().is_empty());
            driver.submit(generation, query, now, Vec::new(), false, 0);
            let summary = wait_for(|| {
                driver.ordinary_search_summary(1).filter(|summary| {
                    summary.generation == generation
                        && summary
                            .providers
                            .iter()
                            .all(|provider| provider.state != OrdinaryProviderState::Pending)
                })
            });
            assert_eq!(summary.providers.len(), 1);
            assert_eq!(summary.providers[0].plugin, owner);
            assert_eq!(summary.providers[0].state, expected);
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
                assert_eq!(
                    rows[0].command_state.as_ref().unwrap().argument.as_deref(),
                    Some(query)
                );
            }
        }
        let queries = fs::read_to_string(scratch.0.join("commands/queries")).unwrap();
        let records: Vec<_> = queries.lines().collect();
        assert_eq!(records.len(), 2);
        assert!(records[0].starts_with("failed-request:"));
        assert!(records[1].starts_with("empty-request:"));
        assert_eq!(records[0].rsplit(':').next(), records[1].rsplit(':').next());
    }
}

#[test]
fn canonical_commands_execute_exact_and_actionless_callbacks_on_the_action_queue() {
    for mode in ["action", "primary-actionless"] {
        let (scratch, pipeline, mut provider, owner) = setup(mode);
        provider
            .request_catalog_build(&owner, 7, Generation::from_raw(1))
            .unwrap();
        assert_catalog(complete(&mut provider));
        let commands = snapshot(&provider, &owner);
        assert_eq!(commands.status, NativeCommandStatus::Ready);
        let source = crikey_app::DeclaredCommandSource {
            instance: commands.instance,
            generation: commands.generation,
            producer: commands.producer,
            publication: commands.revision,
        };
        let driver = crikey_app::NativeDriver::spawn(provider, pipeline, Box::new(|_| {}));
        let endpoint = driver.action_executor();
        let declaration = &commands.declarations[0];
        let mut stale = source.clone();
        stale.publication += 1;
        assert!(endpoint
            .submit_declared_command_with_receipt(declaration, &stale, None)
            .is_err());
        assert!(endpoint
            .submit_declared_command_with_receipt(declaration, &source, Some("forbidden"))
            .is_err());
        let receipt = endpoint
            .submit_declared_command_with_receipt(declaration, &source, None)
            .unwrap();
        assert!(receipt.query_history_allowed);
        let completion = wait_for(|| endpoint.poll_plugin_actions().into_iter().next());
        assert_eq!(completion.request_id, receipt.request_id);
        assert_eq!(completion.plugin, owner);
        assert_eq!(completion.item_id.0, "installed");
        assert_eq!(
            completion.action_id.as_ref().map(|id| id.0.as_str()),
            if mode == "primary-actionless" {
                None
            } else {
                Some("alternate")
            }
        );
        assert_eq!(completion.outcome.unwrap(), crikey_app::ActionEffect::Completed);
        assert_eq!(
            fs::read_to_string(scratch.0.join("commands/executed")).unwrap(),
            if mode == "primary-actionless" {
                "installed:<default>"
            } else {
                "installed:alternate"
            }
        );
        assert!(
            endpoint.poll_plugin_actions().is_empty(),
            "one terminal completion per admission"
        );
    }
}

#[test]
fn negotiated_exact_catalog_worker_binds_host_owned_identity_and_survives_healthy_release() {
    let (_scratch, mut pipeline, mut provider, owner) = setup("action");
    provider
        .request_catalog_build(&owner, 7, Generation::from_raw(1))
        .unwrap();
    let catalog_pid = assert_catalog(complete(&mut provider));
    let commands = snapshot(&provider, &owner);
    assert_eq!(commands.status, NativeCommandStatus::Ready);
    assert_eq!(
        (commands.instance, commands.generation),
        (7, Generation::from_raw(1))
    );
    assert_ne!(commands.producer, 0);
    let declaration = &commands.declarations[0];
    assert_eq!(
        declaration.label, catalog_pid,
        "declarations must run in the catalog-producing child"
    );
    assert_eq!(declaration.reference.provider_id, owner);
    assert_eq!(declaration.availability, CommandAvailability::Available);
    let ExecutableTarget::Item { item_id, action_id } = &declaration.executable_target else {
        panic!("plugin gained host-target authority");
    };
    assert_eq!(item_id.0, "installed");
    assert_eq!(action_id.as_ref().unwrap().0, "alternate");
    let frame = provider.drive_query(&mut pipeline, "new worker", 10).unwrap();
    assert!(
        frame.rows.iter().any(|row| row.label != catalog_pid),
        "static healthy producer must have been released"
    );
    let after = snapshot(&provider, &owner);
    assert!(
        Arc::ptr_eq(&commands, &after),
        "preview-worker replacement must not invalidate an installed command"
    );
    assert!(provider.dispatch_failures().is_empty());
}

#[test]
fn unsupported_invalid_and_terminal_callback_outcomes_preserve_ordinary_catalogs() {
    for mode in [
        "unsupported",
        "bad-target",
        "bad-action",
        "host-action",
        "bad-arguments",
        "error",
        "cancelled",
        "deadline",
    ] {
        let (_scratch, _pipeline, mut provider, owner) = setup(mode);
        provider
            .request_catalog_build(&owner, 1, Generation::from_raw(1))
            .unwrap();
        assert_catalog(complete(&mut provider));
        let commands = snapshot(&provider, &owner);
        match mode {
            "unsupported" => assert_eq!(commands.status, NativeCommandStatus::Unsupported),
            "bad-target" | "bad-action" | "host-action" | "bad-arguments" => {
                assert!(matches!(commands.status, NativeCommandStatus::Invalid(_)))
            }
            "cancelled" => assert_eq!(commands.status, NativeCommandStatus::Cancelled),
            _ => assert!(
                matches!(commands.status, NativeCommandStatus::Failed(_)),
                "{mode}: {:?}",
                commands.status
            ),
        }
        assert!(commands.declarations.is_empty());
    }
}

#[test]
fn undrained_healthy_released_catalog_command_executes_with_its_original_source() {
    let (scratch, mut pipeline, mut provider, owner) = setup("action");
    provider
        .request_catalog_build(&owner, 1, Generation::from_raw(1))
        .unwrap();
    await_catalog_retirement(&pipeline, &owner);
    // Retirement proves the catalog replied and released before this query
    // starts a replacement; publication still waits in the catalog mailbox.
    let replacement = provider.drive_query(&mut pipeline, "replacement", 1).unwrap();
    let catalog_pid = assert_catalog(complete(&mut provider));
    assert!(
        replacement.rows.iter().any(|row| row.label != catalog_pid),
        "the query must have used a different physical worker"
    );
    let commands = snapshot(&provider, &owner);
    let [declaration] = commands.declarations.as_ref() else {
        panic!("the released catalog must retain its one declared command");
    };
    assert_eq!(
        declaration.label, catalog_pid,
        "replacement queries cannot lend their producer to the frozen declaration"
    );
    assert_eq!(declaration.reference.provider_id, owner);
    let ExecutableTarget::Item { item_id, action_id } = &declaration.executable_target else {
        panic!("the plugin command must retain its catalog item target");
    };
    assert_eq!(item_id.0, "installed");
    assert_eq!(action_id.as_ref().unwrap().0, "alternate");
    let source = crikey_app::DeclaredCommandSource {
        instance: commands.instance,
        generation: commands.generation,
        producer: commands.producer,
        publication: commands.revision,
    };
    let driver = crikey_app::NativeDriver::spawn(provider, pipeline, Box::new(|_| {}));
    let endpoint = driver.action_executor();
    let receipt = endpoint
        .submit_declared_command_with_receipt(declaration, &source, None)
        .unwrap();
    let completion = wait_for(|| endpoint.poll_plugin_actions().into_iter().next());
    assert_eq!(completion.request_id, receipt.request_id);
    assert_eq!(completion.plugin, owner);
    assert_eq!(completion.item_id, *item_id);
    assert_eq!(completion.action_id, *action_id);
    assert_eq!(completion.outcome.unwrap(), crikey_app::ActionEffect::Completed);
    assert_eq!(
        fs::read_to_string(scratch.0.join("commands/executed")).unwrap(),
        "installed:alternate"
    );
    assert!(
        endpoint.poll_plugin_actions().is_empty(),
        "one terminal completion"
    );
}

#[test]
fn newer_catalog_request_and_explicit_invalidation_fence_stale_publication() {
    let (scratch, pipeline, mut provider, owner) = setup("gated");
    provider
        .request_catalog_build(&owner, 1, Generation::from_raw(1))
        .unwrap();
    provider
        .request_catalog_build(&owner, 2, Generation::from_raw(2))
        .unwrap();
    fs::write(scratch.0.join("commands/release"), "go").unwrap();
    await_catalog_retirement(&pipeline, &owner);
    let results = provider.take_catalog_results();
    assert_eq!(results.len(), 2);
    assert!(results
        .iter()
        .any(|result| matches!(result, CatalogBuildResult::Obsolete(_))));
    assert_eq!(snapshot(&provider, &owner).instance, 2);
    let revision = snapshot(&provider, &owner).revision;
    provider.invalidate_commands(&owner);
    let revoked = snapshot(&provider, &owner);
    assert!(revoked.revision > revision);
    assert_eq!(revoked.status, NativeCommandStatus::Unavailable);
    assert!(revoked.declarations.is_empty());
    provider
        .request_catalog_build(&owner, 3, Generation::from_raw(3))
        .unwrap();
    provider.invalidate_commands(&owner);
    await_catalog_retirement(&pipeline, &owner);
    assert!(matches!(complete(&mut provider), CatalogBuildResult::Obsolete(_)));
    assert_eq!(
        snapshot(&provider, &owner).status,
        NativeCommandStatus::Unavailable
    );
}

#[test]
fn repeated_target_discovery_and_invocation_reject_any_duplicate_action_id() {
    for mode in ["repeated", "repeated-unrelated-duplicate", "repeated-duplicate"] {
        let (scratch, pipeline, mut provider, owner) = setup(mode);
        provider
            .request_catalog_build(&owner, 1, Generation::from_raw(1))
            .unwrap();
        assert_catalog(complete(&mut provider));
        let commands = snapshot(&provider, &owner);
        if mode == "repeated" {
            assert_eq!(commands.status, NativeCommandStatus::Ready);
            assert_eq!(commands.declarations.len(), 128);
            for (index, declaration) in commands.declarations.iter().enumerate() {
                assert_eq!(declaration.reference.provider_id, owner);
                assert_eq!(declaration.reference.command_id, format!("repeat-{index}"));
                let ExecutableTarget::Item { item_id, action_id } = &declaration.executable_target else {
                    panic!("repeated item target acquired host authority");
                };
                assert_eq!(item_id.0, "installed");
                assert_eq!(action_id.as_ref().unwrap().0, "alternate");
            }
        } else {
            assert!(
                matches!(commands.status, NativeCommandStatus::Invalid(_)),
                "{mode}"
            );
            assert!(commands.declarations.is_empty());
        }
        let declaration = commands.declarations.first().cloned().unwrap_or_else(|| {
            crikey_core::command::CommandDeclaration {
                reference: crikey_core::command::CommandRef {
                    provider_id: owner.clone(),
                    command_id: "repeat-0".into(),
                },
                label: "Repeated 0".into(),
                executable_target: ExecutableTarget::Item {
                    item_id: crikey_core::ItemId("installed".into()),
                    action_id: Some(crikey_core::ActionId("alternate".into())),
                },
                availability: CommandAvailability::Available,
                argument_policy: crikey_core::ArgumentPolicy::Forbidden,
            }
        });
        let source = crikey_app::DeclaredCommandSource {
            instance: commands.instance,
            generation: commands.generation,
            producer: commands.producer,
            publication: commands.revision,
        };
        let driver = crikey_app::NativeDriver::spawn(provider, pipeline, Box::new(|_| {}));
        let endpoint = driver.action_executor();
        let submission = endpoint.submit_declared_command_with_receipt(&declaration, &source, None);
        if mode == "repeated" {
            let receipt = submission.expect("a discovered valid target must pass canonical admission");
            let completion = wait_for(|| endpoint.poll_plugin_actions().into_iter().next());
            assert_eq!(completion.request_id, receipt.request_id);
            assert_eq!(completion.outcome.unwrap(), crikey_app::ActionEffect::Completed);
            assert_eq!(
                fs::read_to_string(scratch.0.join("commands/executed")).unwrap(),
                "installed:alternate"
            );
        } else {
            assert!(
                submission.is_err(),
                "invalid discovery cannot be revived by a forged declaration: {mode}"
            );
            assert!(endpoint.poll_plugin_actions().is_empty());
            assert!(!scratch.0.join("commands/executed").exists());
        }
    }
}

#[test]
fn invalidation_before_first_catalog_completion_publishes_explicit_revocation() {
    let (scratch, pipeline, mut provider, owner) = setup("gated");
    provider
        .request_catalog_build(&owner, 1, Generation::from_raw(1))
        .unwrap();
    provider.invalidate_commands(&owner);
    let revoked = snapshot(&provider, &owner);
    assert_eq!(revoked.status, NativeCommandStatus::Unavailable);
    assert!(revoked.declarations.is_empty());
    fs::write(scratch.0.join("commands/release"), "go").unwrap();
    await_catalog_retirement(&pipeline, &owner);
    assert!(matches!(complete(&mut provider), CatalogBuildResult::Obsolete(_)));
    assert!(Arc::ptr_eq(&revoked, &snapshot(&provider, &owner)));
}

#[test]
fn omitted_action_validates_actual_primary_without_rewriting_the_declaration() {
    for mode in [
        "primary-host",
        "primary-category",
        "primary-duplicate",
        "primary-plugin-host-alternate",
        "primary-actionless",
    ] {
        let (_scratch, _pipeline, mut provider, owner) = setup(mode);
        provider
            .request_catalog_build(&owner, 1, Generation::from_raw(1))
            .unwrap();
        assert_catalog(complete(&mut provider));
        let commands = snapshot(&provider, &owner);
        if matches!(mode, "primary-host" | "primary-category" | "primary-duplicate") {
            assert!(
                matches!(commands.status, NativeCommandStatus::Invalid(_)),
                "{mode}"
            );
            assert!(commands.declarations.is_empty());
        } else {
            assert_eq!(commands.status, NativeCommandStatus::Ready, "{mode}");
            assert_eq!(commands.declarations.len(), 1);
            let ExecutableTarget::Item { item_id, action_id } = &commands.declarations[0].executable_target
            else {
                panic!("primary dispatch acquired host target authority");
            };
            assert_eq!(item_id.0, "installed");
            assert!(action_id.is_none(), "omitted action must remain omitted");
        }
    }
}

#[test]
fn permanent_native_withdrawal_removes_declared_rows_until_genuinely_fresh_source_admission() {
    use crikey_app::{
        ActionEffect, ActionSubmission, App, CommandCompositionContext, CommandInvokeError,
        CommandSubmission, NativeDriver, PluginActionRouter, SearchService,
    };
    use crikey_ui::ActionTarget;

    for ready_first in [false, true] {
        let (scratch, pipeline, mut provider, owner) = setup("action");
        let initial_generation = Generation::from_raw(1);
        provider
            .request_catalog_build(&owner, 1, initial_generation)
            .unwrap();
        let CatalogBuildResult::Complete(catalog) = complete(&mut provider) else {
            panic!("real initial catalog must complete");
        };
        let mut search = SearchService::new(App::new());
        for stage in [
            crikey_app::StartupStage::WindowAndHotkey,
            crikey_app::StartupStage::PersistedCatalog,
            crikey_app::StartupStage::AcceptQueries,
        ] {
            search.complete_stage(stage).unwrap();
        }
        let original_catalog = (catalog.instance, catalog.generation, catalog.items.clone());
        catalog.publish(&mut search).unwrap();
        let installed = snapshot(&provider, &owner);
        let reference = installed.declarations[0].reference.clone();
        let old_label = installed.declarations[0].label.clone();
        search.intake_native_commands(&installed).unwrap();
        let host = search
            .command_snapshot()
            .commands
            .iter()
            .find(|(reference, _)| reference.provider_id.0 == "crikey.host")
            .map(|(reference, command)| (reference.clone(), command.incarnation))
            .unwrap();
        let mut preferences = (*search.command_preferences_snapshot()).clone();
        preferences.revision += 1;
        preferences.preferences.favorites = vec![host.0.clone()];
        search.publish_command_preferences(Arc::new(preferences));
        let old_revision = search.command_snapshot().revision;
        let mut query_generation = search.submit_query(&old_label).unwrap();
        assert!(search
            .compose_command_rows(CommandCompositionContext::root(query_generation, &old_label))
            .iter()
            .any(|row| row.target == ActionTarget::Command(reference.clone())));

        search.revoke_runtime_owners(&[owner.clone()]).unwrap();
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
        assert_eq!(saved[0].target, ActionTarget::Command(host.0.clone()));
        assert!(saved[0].command_state.as_ref().unwrap().available);
        assert_eq!(saved[0].command_state.as_ref().unwrap().favorite, Some(0));

        search.set_command_owner_enabled(&owner, true).unwrap();
        // Restore the exact SDK-produced canonical items and their original
        // correlation. Missing targets must not mask a lost delivery watermark.
        search
            .replace_catalog(&owner, original_catalog.0, original_catalog.2.clone())
            .unwrap();
        search
            .accept_command_catalog(&owner, original_catalog.0, original_catalog.1)
            .unwrap();
        let ExecutableTarget::Item { item_id, action_id } = &installed.declarations[0].executable_target
        else {
            panic!("real native declaration must target its canonical item");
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
            .find(|hit| hit.item.plugin_id == owner && &hit.item.stable_id == item_id)
            .expect("old canonical target must actually be present before replay");
        assert_eq!(canonical.item.label, original.label);
        assert_eq!(canonical.item.target, original.target);
        assert!(canonical
            .item
            .actions
            .iter()
            .any(|action| Some(&action.action_id) == action_id.as_ref()));
        query_generation = search.submit_query(&old_label).unwrap();
        search.intake_native_commands(&installed).unwrap();
        assert_eq!(search.command_snapshot().revision, withdrawn_revision);
        assert!(search
            .command_management_rows()
            .iter()
            .all(|row| row.target != ActionTarget::Command(reference.clone())));
        assert!(!search.command_snapshot().commands.contains_key(&reference));
        assert!(search
            .compose_command_rows(CommandCompositionContext::root(query_generation, &old_label))
            .iter()
            .all(|row| row.target != ActionTarget::Command(reference.clone())));
        assert!(matches!(
            search.invoke_command(&reference, None, old_revision),
            Err(CommandInvokeError::Stale { .. })
        ));
        assert!(matches!(
            search.invoke_command(&reference, None, withdrawn_revision),
            Err(CommandInvokeError::Unavailable)
        ));
        assert_eq!(search.command_snapshot().commands[&host.0].incarnation, host.1);

        // A fresh real SDK publication is not permanently banned. Its source
        // must match a newly admitted catalog, in either delivery order.
        await_catalog_retirement(&pipeline, &owner);
        let fresh_generation = Generation::from_raw(2);
        provider
            .request_catalog_build(&owner, 2, fresh_generation)
            .unwrap();
        let CatalogBuildResult::Complete(catalog) = complete(&mut provider) else {
            panic!("fresh real catalog must complete");
        };
        let fresh = snapshot(&provider, &owner);
        assert!(fresh.revision > installed.revision);
        assert_eq!(fresh.instance, 2);
        if ready_first {
            search.intake_native_commands(&fresh).unwrap();
            assert!(!search.command_snapshot().commands.contains_key(&reference));
        }
        catalog.publish(&mut search).unwrap();
        search.intake_native_commands(&fresh).unwrap();
        let admitted = search.command_snapshot();
        let admitted_revision = admitted.revision;
        let command = &admitted.commands[&reference];
        assert_eq!(command.declaration.label, fresh.declarations[0].label);
        assert_eq!(command.declaration.availability, CommandAvailability::Available);
        search.intake_native_commands(&installed).unwrap();
        assert_eq!(search.command_snapshot().revision, admitted_revision);
        let query_generation = search.submit_query(&fresh.declarations[0].label).unwrap();
        let rows = search.compose_command_rows(CommandCompositionContext::root(
            query_generation,
            &fresh.declarations[0].label,
        ));
        let row = rows
            .iter()
            .find(|row| row.target == ActionTarget::Command(reference.clone()))
            .unwrap();
        assert!(row.source.is_some());
        assert!(row.command_state.as_ref().unwrap().available);
        assert_eq!(search.command_snapshot().commands[&host.0].incarnation, host.1);

        let driver = NativeDriver::spawn(provider, pipeline, Box::new(|_| {}));
        let endpoint = driver.action_executor();
        let mut router = PluginActionRouter::default();
        router.register([owner.clone()], endpoint.clone()).unwrap();
        search.set_plugin_action_router(Arc::new(router));
        let CommandSubmission::Action { receipt, .. } = search
            .invoke_command(&reference, None, admitted_revision)
            .unwrap()
        else {
            panic!("fresh declaration must enter real native action admission");
        };
        let ActionSubmission::Pending(request_id) = receipt.submission else {
            panic!("native action must be queued");
        };
        let completion = wait_for(|| endpoint.poll_plugin_actions().into_iter().next());
        assert_eq!(completion.request_id, request_id);
        assert_eq!(completion.outcome.unwrap(), ActionEffect::Completed);
        assert_eq!(
            fs::read_to_string(scratch.0.join("commands/executed")).unwrap(),
            "installed:alternate"
        );
    }
}

#[test]
fn canonical_source_revoked_during_real_lazy_startup_never_executes() {
    let (scratch, pipeline, mut provider, owner) = setup("action");
    provider
        .request_catalog_build(&owner, 7, Generation::from_raw(1))
        .unwrap();
    assert_catalog(complete(&mut provider));
    let commands = snapshot(&provider, &owner);
    let source = crikey_app::DeclaredCommandSource {
        instance: commands.instance,
        generation: commands.generation,
        producer: commands.producer,
        publication: commands.revision,
    };
    let package = scratch.0.join("commands");
    fs::write(package.join("startup-block"), "").unwrap();
    let driver = crikey_app::NativeDriver::spawn(provider, pipeline, Box::new(|_| {}));
    let actions = driver.action_executor();
    let receipt = actions
        .submit_declared_command_with_receipt(&commands.declarations[0], &source, None)
        .unwrap();
    wait_for(|| package.join("startup-entered").exists().then_some(()));
    driver.invalidate_commands(&owner);
    fs::write(package.join("startup-release"), "").unwrap();
    let completion = wait_for(|| actions.poll_plugin_actions().into_iter().next());
    assert_eq!(completion.request_id, receipt.request_id);
    let refusal = completion
        .outcome
        .expect_err("revocation during startup must fence execute");
    assert!(
        refusal.to_string().contains("source is no longer current"),
        "{refusal}"
    );
    assert!(!package.join("executed").exists());
    assert!(actions.poll_plugin_actions().is_empty());
}
