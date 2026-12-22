use super::*;
use crikey_core::result_presentation::ItemPresentation;
use crikey_core::structured_arguments::{ArgumentField, ArgumentSchema, FieldId, FieldKind};
use crikey_core::{ArgumentPolicy, Category, ExecutionPolicy, HitPolicy, Item};

fn owner() -> PluginId {
    PluginId("route.owner".into())
}
fn target(index: usize) -> OwnedItem {
    OwnedItem {
        owner: owner(),
        item: ItemId(format!("item-{index}")),
    }
}
pub(crate) fn descriptor(count: usize) -> Arc<ViewDescriptor> {
    Arc::new(ViewDescriptor {
        title: "Grid".into(),
        definitions: (0..count)
            .map(|index| RouteItemDefinition {
                item: Item {
                    stable_id: target(index).item,
                    plugin_id: owner(),
                    category: Category::Application,
                    label: format!("Item {index}"),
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
                action_sections: vec![crikey_core::structured_view::ActionSection {
                    id: "actions".into(),
                    label: "Actions".into(),
                    entries: vec![ActionMenuEntry::Action(ExecutablePresentation {
                        action: None,
                        schema: None,
                        shortcut: None,
                        destructive: false,
                    })],
                }],
            })
            .collect::<Vec<_>>()
            .into(),
        view: StandardView::Grid(GridView {
            columns: 3,
            collection: CollectionView {
                items: (0..count)
                    .map(|index| ItemPresentation {
                        target: target(index),
                        section: None,
                        scopes: vec![],
                        image: None,
                    })
                    .collect::<Vec<_>>()
                    .into(),
                sections: vec![],
                scopes: vec![],
                initial_selection: (count > 0).then(|| target(0)),
                initial_scope: None,
            },
        }),
    })
}
fn open(model: &mut LauncherViewModel, route: &str, descriptor: Arc<ViewDescriptor>) -> ViewExecutionContext {
    let request = model
        .open_standard_route(owner(), 7, StructuredRouteOutcome::Push(RouteId(route.into())))
        .unwrap();
    let context = ViewExecutionContext {
        route: request.route,
        session: request.session,
        revision: NonZeroU64::new(11).unwrap(),
    };
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: context.clone(),
            descriptor
        }
    ));
    context
}
#[test]
fn settled_first_click_receipt_releases_departed_collection_pixels() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut prior = (*descriptor(3)).clone();
    let image = Arc::new(crikey_core::PreviewImage {
        width: 512,
        height: 512,
        rgba: vec![255; 512 * 512 * 4],
    });
    let pixels = Arc::downgrade(&image);
    let StandardView::Grid(grid) = &mut prior.view else {
        unreachable!()
    };
    Arc::make_mut(&mut grid.collection.items)[1].image = Some(image);
    let original = open(&mut model, "pixels", Arc::new(prior));
    model.apply(UiCommand::StandardSelect {
        context: original.clone(),
        target: target(1),
    });
    assert!(pixels.upgrade().is_some());
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: ViewExecutionContext {
                revision: NonZeroU64::new(12).unwrap(),
                ..original
            },
            descriptor: descriptor(3),
        }
    ));
    assert!(
        model.standard_pointer_source.is_some(),
        "exact second packet may still be in transit"
    );
    assert!(
        pixels.upgrade().is_none(),
        "compact receipt cannot retain departed raster allocation"
    );
    assert_eq!(
        model
            .standard_pointer_source
            .as_ref()
            .unwrap()
            .descriptor
            .definitions
            .len(),
        1
    );
}

#[test]
fn second_click_painted_pending_survives_terminal_before_packet_only_for_unchanged_source() {
    for changed in [false, true] {
        let mut model = LauncherViewModel::new();
        model.activate();
        let original = open(&mut model, "race", descriptor(3));
        model.apply(UiCommand::StandardSelect {
            context: original.clone(),
            target: target(1),
        });
        assert!(model.standard_refresh_pending);
        // Packet was painted before this terminal was drained by the host.
        let packet = UiCommand::StandardDoubleClick {
            context: original.clone(),
            executable: ExecutableKey {
                target: target(1),
                action: None,
            },
        };
        let mut replacement = (*descriptor(3)).clone();
        if changed {
            Arc::make_mut(&mut replacement.definitions)[1].item.target = "changed executable".into();
        }
        let current = ViewExecutionContext {
            revision: NonZeroU64::new(12).unwrap(),
            ..original
        };
        assert!(model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context: current.clone(),
                descriptor: Arc::new(replacement),
            }
        ));
        let effect = model.apply(packet.clone());
        if changed {
            assert!(effect.is_none());
        } else {
            assert!(matches!(effect, Some(UiEffect::ExecuteStandard { context, .. }) if context == current));
        }
        assert!(model.apply(packet).is_none(), "old-context packet is single-use");
    }
}

#[test]
fn explicit_input_covers_replaced_root_and_back_reopens_fresh_authority() {
    for replace in [false, true] {
        let mut model = LauncherViewModel::new();
        model.activate();
        let request = model
            .open_standard_route(
                owner(),
                7,
                if replace {
                    StructuredRouteOutcome::Replace(RouteId("prior".into()))
                } else {
                    StructuredRouteOutcome::Push(RouteId("prior".into()))
                },
            )
            .unwrap();
        let original = ViewExecutionContext {
            route: request.route,
            session: request.session,
            revision: NonZeroU64::new(11).unwrap(),
        };
        assert!(model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context: original.clone(),
                descriptor: descriptor(2),
            }
        ));
        let old_view = model.view().unwrap().0;
        assert!(model.open_root_input(RootInputScope::Clear));
        assert_eq!(model.view().unwrap().1, ViewKind::RootList);
        assert!(model.standard_surface().is_none());
        assert_eq!(
            model.apply(UiCommand::SetQuery("Other command".into())),
            Some(UiEffect::Query("Other command".into()))
        );
        assert!(model
            .apply(UiCommand::StandardActivate {
                context: original.clone(),
                executable: ExecutableKey {
                    target: target(0),
                    action: None
                },
            })
            .is_none());
        model.apply(UiCommand::Back);
        assert!(
            matches!(model.take_page_reopen(), Some(NavigationRoute::Standard { route, .. })
            if route.0 == "prior")
        );
        assert_ne!(model.view().unwrap().0, old_view);
        let fresh = model
            .open_standard_route(
                owner(),
                7,
                StructuredRouteOutcome::Replace(RouteId("prior".into())),
            )
            .unwrap();
        assert_ne!(fresh.session.surface, original.session.surface);
    }
}

#[test]
fn typed_root_input_replaces_standard_owner_and_back_restores_form_draft() {
    use crikey_core::structured_arguments::{NonSecretDraft, NonSecretValue};
    for form in [false, true] {
        let mut model = LauncherViewModel::new();
        model.activate();
        let schema = Arc::new(ArgumentSchema {
            fields: vec![ArgumentField {
                id: FieldId("name".into()),
                label: "Name".into(),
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
        });
        let mut prior = (*descriptor(1)).clone();
        if form {
            if let ActionMenuEntry::Action(action) =
                &mut Arc::make_mut(&mut prior.definitions)[0].action_sections[0].entries[0]
            {
                action.schema = Some(schema.clone());
            }
            prior.view = StandardView::Form(FormView {
                submit: ExecutableKey {
                    target: target(0),
                    action: None,
                },
            });
        }
        let original = open(&mut model, "prior-owner", Arc::new(prior));
        if form {
            let revision = model.inline_arguments().unwrap().revision;
            model.apply(UiCommand::SetTypedDraft {
                revision,
                draft_revision: 1,
                draft: [(FieldId("name".into()), NonSecretValue::Text("prior draft".into()))].into(),
            });
        }
        assert!(model.open_root_input(RootInputScope::Clear));
        assert_eq!(model.view().unwrap().1, ViewKind::RootList);
        assert!(model.standard_surface().is_none());
        assert!(model.inline_arguments().is_none());
        let generation = Generation::from_raw(100);
        model.apply(UiCommand::SetQuery("Other typed command".into()));
        model.begin_generation(generation);
        let executable = ExecutableKey {
            target: OwnedItem {
                owner: PluginId("other.owner".into()),
                item: ItemId("typed".into()),
            },
            action: None,
        };
        assert!(model.open_inline_arguments(
            500,
            executable.clone(),
            schema.clone(),
            PublicationIdentity::Catalog {
                instance: 1,
                generation,
                producer: 1,
                publication: 1,
            },
            None,
        ));
        let input = model.inline_arguments().unwrap();
        assert_eq!(input.executable, executable);
        assert!(Arc::ptr_eq(&input.schema, &schema));
        assert!(input.view_context.is_none());
        assert!(model.accepts_typed_input(input.revision, input.view, input.generation));
        model.apply(UiCommand::Back);
        assert!(matches!(
            model.take_page_reopen(),
            Some(NavigationRoute::Standard { .. })
        ));
        if form {
            let input = model.inline_arguments().unwrap();
            assert_eq!(
                input.draft.as_ref(),
                &NonSecretDraft {
                    executable: ExecutableKey {
                        target: target(0),
                        action: None
                    },
                    values: [(FieldId("name".into()), NonSecretValue::Text("prior draft".into()))].into(),
                }
            );
            assert!(!model.accepts_typed_input(input.revision, input.view, input.generation));
        }
        let request = model
            .open_standard_route(
                owner(),
                7,
                StructuredRouteOutcome::Replace(RouteId("prior-owner".into())),
            )
            .unwrap();
        assert_ne!(request.session.surface, original.session.surface);
    }
}

#[test]
fn standard_query_byte_refusal_preserves_editable_route_and_selection() {
    for query in ["a".repeat(8193), "é".repeat(4097)] {
        let mut model = LauncherViewModel::new();
        model.activate();
        let context = open(&mut model, "query", descriptor(3));
        model.apply(UiCommand::StandardSelect {
            context: context.clone(),
            target: target(1),
        });
        model.set_standard_refresh_pending(false);
        let before = model.standard_host_state();
        assert!(model.apply(UiCommand::SetQuery(query)).is_none());
        assert_eq!(model.query, "");
        assert_eq!(model.standard_host_state().selected, before.selected);
        assert!(!model.standard_refresh_pending);
        assert_eq!(model.standard_surface().unwrap().context, context);
        assert!(model
            .frame()
            .unwrap()
            .navigation
            .unavailable
            .unwrap()
            .contains("8 KiB"));
        assert_eq!(
            model.apply(UiCommand::SetQuery("valid".into())),
            Some(UiEffect::RefreshStandard(ViewRefreshReason::Query))
        );
        let request = model.standard_refresh_request(ViewRefreshReason::Query).unwrap();
        assert_eq!(request.query, "valid");
        assert!(request.validate().is_ok());
        assert!(model.frame().unwrap().navigation.unavailable.is_none());
    }
}

#[test]
fn stale_viewport_after_back_cannot_overwrite_restored_anchor() {
    let mut model = LauncherViewModel::new();
    model.activate();
    open(&mut model, "first", descriptor(40));
    let first = model.view().unwrap().0;
    let saved = LogicalScroll { row: 17, offset: 6.0 };
    model.apply(UiCommand::SetLogicalScroll {
        view: first,
        scroll: saved.clone(),
    });
    open(&mut model, "second", descriptor(40));
    let second = model.view().unwrap().0;
    model.apply(UiCommand::Back);
    model.apply(UiCommand::SetLogicalScroll {
        view: second,
        scroll: LogicalScroll {
            row: 31,
            offset: 12.0,
        },
    });
    assert_eq!(model.navigation_scroll, saved);
    let restored = model.view().unwrap().0;
    let current = LogicalScroll { row: 18, offset: 2.0 };
    model.apply(UiCommand::SetLogicalScroll {
        view: restored,
        scroll: current.clone(),
    });
    assert_eq!(model.navigation_scroll, current);
}

#[test]
fn grid_spatial_selection_and_actionless_execution_keep_exact_context() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "grid", descriptor(8));
    model.apply(UiCommand::SelectNext);
    assert_eq!(model.selected, 3);
    model.apply(UiCommand::StandardHorizontal(true));
    assert_eq!(model.selected, 4);
    context.revision = NonZeroU64::new(12).unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: context.clone(),
            descriptor: descriptor(8)
        }
    ));
    let Some(UiEffect::ExecuteStandard {
        context: actual,
        executable,
        ..
    }) = model.apply(UiCommand::ExecuteDefault)
    else {
        panic!("route did not execute");
    };
    assert_eq!(actual, context);
    assert_eq!(executable.target, target(4));
    assert!(executable.action.is_none());
}

#[test]
fn grid_down_reaches_the_ragged_last_row_before_stopping() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "grid", descriptor(5));
    model.apply(UiCommand::StandardSelect {
        context: context.clone(),
        target: target(2),
    });
    context.revision = NonZeroU64::new(12).unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: context.clone(),
            descriptor: descriptor(5),
        }
    ));
    assert!(matches!(
        model.apply(UiCommand::SelectNext),
        Some(UiEffect::RefreshStandard(ViewRefreshReason::Selection))
    ));
    assert_eq!(model.standard_host_state().selected, Some(target(4)));
    assert_eq!(
        model
            .standard_refresh_request(ViewRefreshReason::Selection)
            .unwrap()
            .state
            .unwrap()
            .selected,
        Some(target(4))
    );
    context.revision = NonZeroU64::new(13).unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context,
            descriptor: descriptor(5),
        }
    ));
    model.apply(UiCommand::SelectNext);
    assert_eq!(model.standard_host_state().selected, Some(target(4)));
}
#[test]
fn refresh_retires_old_queued_actions_without_root_collision_lookup() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let context = open(&mut model, "grid", descriptor(2));
    let executable = ExecutableKey {
        target: target(0),
        action: None,
    };
    let mut replacement = context.clone();
    replacement.revision = NonZeroU64::new(12).unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: replacement,
            descriptor: descriptor(2)
        }
    ));
    assert!(model
        .apply(UiCommand::StandardActivate { context, executable })
        .is_none());
}
#[test]
fn back_reopens_same_logical_entry_on_fresh_surface_without_action_replay() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let original = open(&mut model, "first", descriptor(2));
    open(&mut model, "second", descriptor(2));
    model.apply(UiCommand::Back);
    let Some(NavigationRoute::Standard {
        owner: plugin,
        producer,
        route,
        ..
    }) = model.take_page_reopen()
    else {
        panic!("missing restored route");
    };
    let request = model
        .open_standard_route(plugin, producer, StructuredRouteOutcome::Replace(route))
        .unwrap();
    assert_eq!(request.mode, ViewRequestMode::Open);
    assert_eq!(request.session.logical_view, original.session.logical_view);
    assert_ne!(request.session.surface, original.session.surface);
    assert!(request.previous_revision.is_none());
}
#[test]
fn unavailable_route_retains_back_and_settings() {
    let mut model = LauncherViewModel::new();
    model.activate();
    open(&mut model, "grid", descriptor(2));
    model.standard_unavailable();
    assert!(model.frame().unwrap().navigation.can_go_back);
    model.apply(UiCommand::OpenSettings);
    assert!(model.is_settings_open());
    model.apply(UiCommand::CloseSettings);
    model.apply(UiCommand::Back);
    assert_eq!(model.view().unwrap().1, ViewKind::RootList);
}
#[test]
fn route_depth_uses_existing_sixteen_entry_stack() {
    let mut model = LauncherViewModel::new();
    model.activate();
    for index in 0..15 {
        open(&mut model, &format!("route-{index}"), descriptor(0));
    }
    assert!(model
        .open_standard_route(
            owner(),
            7,
            StructuredRouteOutcome::Push(RouteId("overflow".into()))
        )
        .is_none());
    assert_eq!(model.navigation_stack.len(), 15);
}
#[test]
fn form_reuses_editor_and_restores_only_matching_nonsecret_drafts() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let key = ExecutableKey {
        target: target(0),
        action: None,
    };
    let schema = Arc::new(ArgumentSchema {
        fields: vec![ArgumentField {
            id: FieldId("password".into()),
            label: "Password".into(),
            required: true,
            placeholder: None,
            validation_message: None,
            kind: FieldKind::Password {
                min_bytes: 1,
                max_bytes: 128,
            },
        }],
    });
    let mut form = (*descriptor(1)).clone();
    form.view = StandardView::Form(FormView { submit: key.clone() });
    let mut definitions = form.definitions.to_vec();
    let ActionMenuEntry::Action(binding) = &mut definitions[0].action_sections[0].entries[0] else {
        unreachable!()
    };
    binding.schema = Some(schema);
    form.definitions = definitions.into();
    let context = open(&mut model, "form", Arc::new(form));
    let input = model.inline_arguments().unwrap();
    assert_eq!(input.executable, key);
    assert!(model.accepts_typed_draft(input.revision, input.draft_revision, input.view, input.generation));
    assert!(input.draft.values.is_empty());
    let retired = (input.revision, input.draft_revision, input.view, input.generation);
    model.apply(UiCommand::StandardActivate {
        context: context.clone(),
        executable: key,
    });
    assert_ne!(model.inline_arguments().unwrap().revision, retired.0);
    assert!(!model.accepts_typed_draft(retired.0, retired.1, retired.2, retired.3));
    model.apply(UiCommand::OpenSettings);
    assert!(model.inline_arguments().is_none());
    assert!(model
        .navigation_stack
        .iter()
        .filter_map(|entry| entry.state.inline_arguments.as_ref())
        .all(|input| input.draft.values.is_empty()));
    assert_eq!(context.revision.get(), 11);
}

fn form_with_distinct_submit(submit: &ExecutableKey) -> Arc<ViewDescriptor> {
    let mut form = (*descriptor(1)).clone();
    form.view = StandardView::Form(FormView {
        submit: submit.clone(),
    });
    let definition = &mut Arc::make_mut(&mut form.definitions)[0];
    definition.actionless_policy = None;
    definition.primary_action = Some(ActionId("primary".into()));
    definition.item.actions = [("primary", "Primary"), ("submit", "Submit")]
        .into_iter()
        .map(|(id, label)| crikey_core::Action {
            action_id: ActionId(id.into()),
            label: label.into(),
            description: String::new(),
            applicable_categories: vec![],
            icon_reference: None,
            execution_policy: ExecutionPolicy::Plugin,
        })
        .collect();
    let mut primary_schema = (*text_schema()).clone();
    primary_schema.fields[0].id = FieldId("primary-only".into());
    definition.action_sections[0].entries = vec![
        ActionMenuEntry::Action(ExecutablePresentation {
            action: Some(ActionId("primary".into())),
            schema: Some(Arc::new(primary_schema)),
            shortcut: None,
            destructive: false,
        }),
        ActionMenuEntry::Action(ExecutablePresentation {
            action: submit.action.clone(),
            schema: Some(text_schema()),
            shortcut: None,
            destructive: false,
        }),
    ];
    Arc::new(form)
}

#[test]
fn form_menu_and_queued_non_submit_activation_preserve_submit_editor() {
    let submit = ExecutableKey {
        target: target(0),
        action: Some(ActionId("submit".into())),
    };
    let mut model = LauncherViewModel::new();
    model.activate();
    let context = open(&mut model, "form", form_with_distinct_submit(&submit));
    let original = model.inline_arguments().unwrap().clone();
    for action in [
        None,
        Some(ActionId("primary".into())),
        Some(ActionId("unknown".into())),
    ] {
        assert!(model
            .apply(UiCommand::StandardActivate {
                context: context.clone(),
                executable: ExecutableKey {
                    target: target(0),
                    action,
                },
            })
            .is_none());
        assert_eq!(model.inline_arguments(), Some(&original));
    }
    let renderer = create_launcher_context();
    let frame = model.frame().unwrap();
    let idle = paint_route(&renderer, &frame, 0.0, vec![]);
    let menu = visible_label(&idle.output, "Actions").expect("form action menu");
    let opened = paint_route(&renderer, &frame, 0.1, route_click(menu.center()));
    for command in opened.commands {
        model.apply(command);
    }
    let popup = paint_route(&renderer, &frame, 0.2, vec![]);
    let primary = visible_label(&popup.output, "Primary").expect("non-submit menu action");
    let clicked = paint_route(&renderer, &frame, 0.3, route_click(primary.center()));
    assert_eq!(
        clicked
            .commands
            .iter()
            .filter(|command| {
                matches!(command, UiCommand::StandardActivate { context: actual, executable }
                    if actual == &context && executable.action == Some(ActionId("primary".into())))
            })
            .count(),
        1
    );
    for command in clicked.commands {
        assert!(model.apply(command).is_none());
    }
    assert_eq!(model.inline_arguments(), Some(&original));
    assert_eq!(model.inline_arguments().unwrap().executable, submit);
}

#[test]
fn cancelled_form_keyboard_footer_and_reducer_reopen_distinct_submit_and_submit_exact_values() {
    use crikey_core::structured_arguments::{
        ActionSubmission, NonSecretValue, StructuredValue, SubmissionArguments,
    };

    for activation in ["keyboard", "footer", "reducer"] {
        let submit = ExecutableKey {
            target: target(0),
            action: Some(ActionId("submit".into())),
        };
        let form = form_with_distinct_submit(&submit);
        let mut model = LauncherViewModel::new();
        model.activate();
        let context = open(&mut model, "form", form.clone());
        let admission = RouteAdmission::worker(
            RouteIdentity {
                owner: owner(),
                route: context.route.clone(),
                incarnation: NonZeroU64::new(7).unwrap(),
            },
            context.surface(),
        )
        .unwrap();
        form.validate(&admission).unwrap();
        let original_revision = model.inline_arguments().unwrap().revision;
        assert_eq!(model.rows.len(), 1);
        assert_eq!(model.selected, 0);
        assert_eq!(
            model.rows[0].default_action.as_ref().unwrap().action_id,
            ActionId("primary".into())
        );

        let renderer = create_launcher_context();
        let mut frame = model.frame().unwrap();
        for command in paint_route(&renderer, &frame, 0.0, vec![]).commands {
            model.apply(command);
        }
        if let Some(updated) = model.frame() {
            frame = updated;
        }
        let cancelled = paint_route(&renderer, &frame, 0.1, vec![press(egui::Key::Escape)]);
        assert!(cancelled
            .commands
            .iter()
            .any(|command| matches!(command, UiCommand::Cancel)));
        for command in cancelled.commands {
            model.apply(command);
        }
        assert!(model.inline_arguments().is_none());
        assert_eq!(model.standard.as_ref().unwrap().context, context);
        for action in [
            None,
            Some(ActionId("primary".into())),
            Some(ActionId("unknown".into())),
        ] {
            assert!(model.standard_execute(action).is_none());
            assert!(
                model.inline_arguments().is_none(),
                "explicit non-submit action must not reopen submit"
            );
        }
        let frame = model.frame().unwrap();
        if activation == "reducer" {
            assert!(model.apply(UiCommand::ExecuteDefault).is_none());
        } else {
            let idle = paint_route(&renderer, &frame, 0.2, vec![]);
            assert!(visible_label(&idle.output, "Primary").is_none());
            assert!(visible_label(&idle.output, "Submit").is_some());
            let commands = if activation == "keyboard" {
                // The native event loop intercepts Enter before forwarding
                // unhandled events to egui; raw egui input bypasses that path.
                vec![crate::native::translate_keyboard(
                    winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
                    winit::event::ElementState::Pressed,
                    winit::keyboard::ModifiersState::empty(),
                    Some(&frame),
                    false,
                    &crate::navigation::CompiledNavigation::default(),
                    crate::navigation::NavigationOwner::Query,
                )
                .expect("native Enter must activate the cancelled form")]
            } else {
                let footer = visible_label(&idle.output, "Submit").expect("submit footer");
                paint_route(&renderer, &frame, 0.3, route_click(footer.center())).commands
            };
            let activations = commands
                .iter()
                .filter(|command| {
                    matches!(command, UiCommand::StandardActivate { context: actual, executable }
                    if actual == &context && executable == &submit)
                })
                .count();
            assert_eq!(
                activations, 1,
                "{activation} must activate form.submit exactly once"
            );
            for command in commands {
                assert!(model.apply(command).is_none());
            }
        }
        let input = model.inline_arguments().expect("submit editor reopened");
        assert_ne!(input.revision, original_revision);
        assert_eq!(input.executable, submit);
        assert_eq!(input.view_context.as_ref(), Some(&context));
        assert_eq!(input.schema.fields[0].id, FieldId("name".into()));
        let mut editor = crate::typed_input::TypedEditor::default();
        let editor_context = create_launcher_context();
        let mut frame = model.frame().unwrap();
        paint_restored_editor(&editor_context, &mut editor, &mut model, &mut frame, vec![]);
        paint_restored_editor(
            &editor_context,
            &mut editor,
            &mut model,
            &mut frame,
            vec![egui::Event::Text("exact form submission".into())],
        );
        let submission = paint_restored_editor(
            &editor_context,
            &mut editor,
            &mut model,
            &mut frame,
            vec![press(egui::Key::Enter)],
        )
        .0
        .expect("valid submit schema must emit a submission");
        assert!(model.accepts_typed_draft(
            submission.revision,
            submission.draft_revision,
            submission.view,
            submission.generation,
        ));
        assert_eq!(submission.values.0.len(), 1);
        assert!(matches!(submission.values.0.get(&FieldId("name".into())),
            Some(StructuredValue::NonSecret(NonSecretValue::Text(value)))
                if value == "exact form submission"));
        let event = ViewEvent {
            route: admission.identity().clone(),
            surface: admission.surface(),
            kind: ViewEventKind::Submit(ActionSubmission {
                executable: model.inline_arguments().unwrap().executable.clone(),
                arguments: SubmissionArguments::Structured(submission.values),
            }),
        };
        form.validate_event(&admission, &model.standard_host_state(), &event)
            .unwrap();
        let ViewEventKind::Submit(dispatched) = event.kind else {
            unreachable!()
        };
        assert_eq!(dispatched.executable, submit);
    }
}
#[test]
fn typed_commit_boundaries_reach_the_exact_form_submission_consumer() {
    use crikey_core::structured_arguments::{
        ActionSubmission, NonSecretValue, StructuredValue, SubmissionArguments,
    };

    for password in [false, true] {
        for ime in [0, 1, 2, 3] {
            let submit = ExecutableKey {
                target: target(0),
                action: Some(ActionId("submit".into())),
            };
            let mut form = (*form_with_distinct_submit(&submit)).clone();
            let schema = Arc::new(ArgumentSchema {
                fields: vec![ArgumentField {
                    id: FieldId("value".into()),
                    label: "Value".into(),
                    required: true,
                    placeholder: None,
                    validation_message: None,
                    kind: if password {
                        FieldKind::Password {
                            min_bytes: 1,
                            max_bytes: 8,
                        }
                    } else {
                        FieldKind::Text {
                            min_bytes: 1,
                            max_bytes: 8,
                            default: None,
                            multiline: false,
                        }
                    },
                }],
            });
            for entry in &mut Arc::make_mut(&mut form.definitions)[0].action_sections[0].entries {
                let ActionMenuEntry::Action(binding) = entry else {
                    unreachable!()
                };
                if binding.action == submit.action {
                    binding.schema = Some(schema.clone());
                }
            }
            let form = Arc::new(form);
            let mut model = LauncherViewModel::new();
            model.activate();
            let context = open(&mut model, "ordered-form", form.clone());
            let admission = RouteAdmission::worker(
                RouteIdentity {
                    owner: owner(),
                    route: context.route.clone(),
                    incarnation: NonZeroU64::new(7).unwrap(),
                },
                context.surface(),
            )
            .unwrap();
            form.validate(&admission).unwrap();
            let renderer = create_launcher_context();
            let mut editor = crate::typed_input::TypedEditor::default();
            let mut frame = model.frame().unwrap();
            paint_restored_editor(&renderer, &mut editor, &mut model, &mut frame, vec![]);
            let events = match ime {
                0 => vec![
                    egui::Event::Text("a".into()),
                    press(egui::Key::Enter),
                    egui::Event::Text("b".into()),
                ],
                1 => vec![
                    egui::Event::Ime(egui::ImeEvent::Enabled),
                    egui::Event::Ime(egui::ImeEvent::Preedit("a".into())),
                    egui::Event::Ime(egui::ImeEvent::Commit("a".into())),
                    press(egui::Key::Enter),
                    egui::Event::Text("b".into()),
                ],
                2 => vec![
                    egui::Event::Ime(egui::ImeEvent::Enabled),
                    egui::Event::Ime(egui::ImeEvent::Preedit("a".into())),
                    press(egui::Key::Enter),
                    egui::Event::Ime(egui::ImeEvent::Commit("a".into())),
                ],
                _ => vec![
                    egui::Event::Paste("123456789".into()),
                    egui::Event::Text("a".into()),
                    press(egui::Key::Enter),
                    egui::Event::Text("b".into()),
                ],
            };
            let (mut submission, _) =
                paint_restored_editor(&renderer, &mut editor, &mut model, &mut frame, events);
            if ime == 2 {
                assert!(submission.is_none(), "composition-owned Enter cannot submit");
                submission = paint_restored_editor(
                    &renderer,
                    &mut editor,
                    &mut model,
                    &mut frame,
                    vec![press(egui::Key::Enter)],
                )
                .0;
            }
            let submission = submission.expect("distinct Enter submits the committed prefix");
            assert!(model.accepts_typed_draft(
                submission.revision,
                submission.draft_revision,
                submission.view,
                submission.generation,
            ));
            let value = submission.values.0.get(&FieldId("value".into())).unwrap();
            match value {
                StructuredValue::Password(value) => assert_eq!(value.expose_plaintext(), "a"),
                StructuredValue::NonSecret(NonSecretValue::Text(value)) => assert_eq!(value, "a"),
                _ => panic!("unexpected field value"),
            }
            let event = ViewEvent {
                route: admission.identity().clone(),
                surface: admission.surface(),
                kind: ViewEventKind::Submit(ActionSubmission {
                    executable: submit.clone(),
                    arguments: SubmissionArguments::Structured(submission.values),
                }),
            };
            form.validate_event(&admission, &model.standard_host_state(), &event)
                .unwrap();
            if password {
                assert!(model.inline_arguments().unwrap().draft.values.is_empty());
            }
            // A new editor must not inherit the discarded suffix or an old
            // private value, even if rendered again on the same egui context.
            editor.retire_unless(None);
            let mut replacement = model.inline_arguments().unwrap().clone();
            replacement.revision += 1;
            replacement.draft = Arc::new(crikey_core::structured_arguments::NonSecretDraft {
                executable: replacement.executable.clone(),
                values: Default::default(),
            });
            let replay = paint_editor(&renderer, &mut editor, Some(&replacement), vec![]);
            assert!(replay.is_none());
            assert!(
                paint_editor(
                    &renderer,
                    &mut editor,
                    Some(&replacement),
                    vec![press(egui::Key::Enter)],
                )
                .is_none(),
                "replacement remains empty"
            );
        }
    }
}

#[test]
fn shared_descriptors_count_once_and_actual_capacity_refuses() {
    let shared = descriptor(4);
    let entry = navigation::Entry {
        route: NavigationRoute::Root,
        rows: Arc::default(),
        state: NavigationRestoration::default(),
        descriptor: Some(shared.clone()),
        admitted_descriptor: None,
        gesture_descriptor: None,
        transient_bytes: 0,
        transient_pixels: 0,
        panel: None,
        render_standard: true,
    };
    let first = navigation::retained_bytes(std::iter::once(&entry));
    let duplicate = entry.clone();
    assert_eq!(
        navigation::retained_bytes([&entry, &duplicate].into_iter()),
        first
    );
    let mut oversized = (*shared).clone();
    oversized.title = String::with_capacity(navigation::MAX_NAVIGATION_BYTES);
    let huge = navigation::Entry {
        descriptor: Some(Arc::new(oversized)),
        ..entry
    };
    assert!(navigation::retained_bytes(std::iter::once(&huge)) > navigation::MAX_NAVIGATION_BYTES);
}

#[test]
fn replacement_does_not_add_a_second_stack_entry() {
    let mut model = LauncherViewModel::new();
    model.activate();
    open(&mut model, "grid", descriptor(2));
    let depth = model.navigation_stack.len();
    let request = model
        .open_standard_route(
            owner(),
            7,
            StructuredRouteOutcome::Replace(RouteId("detail".into())),
        )
        .unwrap();
    assert_eq!(model.navigation_stack.len(), depth);
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: ViewExecutionContext {
                route: request.route,
                session: request.session,
                revision: NonZeroU64::new(12).unwrap()
            },
            descriptor: descriptor(2),
        }
    ));
}

#[test]
fn removed_selection_never_executes_the_replacement_first_item() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "grid", descriptor(2));
    model.apply(UiCommand::StandardHorizontal(true));
    context.revision = NonZeroU64::new(12).unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context,
            descriptor: descriptor(1)
        }
    ));
    assert!(model.apply(UiCommand::ExecuteDefault).is_none());
    assert_eq!(model.frame().unwrap().selected, usize::MAX);
}

#[test]
fn grid_sections_start_new_spatial_rows_and_are_not_targets() {
    assert_eq!(grid_neighbor(1, 7, 3, [2].into_iter(), 2), 3);
    assert_eq!(grid_neighbor(3, 7, 3, [2].into_iter(), -2), 1);
    assert_eq!(grid_neighbor(2, 7, 3, [2].into_iter(), -1), 2);
    assert_eq!(grid_neighbor(4, 7, 3, [2].into_iter(), 1), 4);
    assert_eq!(grid_neighbor(2, 8, 3, [5].into_iter(), 2), 4);
    assert_eq!(grid_neighbor(4, 8, 3, [5].into_iter(), 2), 6);
}

#[test]
fn unsectioned_grid_items_start_a_new_painted_and_keyboard_row() {
    use crikey_core::result_presentation::{Section, SectionId};

    let mut descriptor = (*descriptor(5)).clone();
    let StandardView::Grid(grid) = &mut descriptor.view else {
        unreachable!()
    };
    let section = SectionId("named".into());
    grid.collection.sections.push(Section {
        id: section.clone(),
        label: "Named".into(),
    });
    for item in &mut Arc::make_mut(&mut grid.collection.items)[..2] {
        item.section = Some(section.clone());
    }
    grid.collection.initial_selection = Some(target(1));
    let descriptor = Arc::new(descriptor);
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "mixed-sections", descriptor.clone());
    let admission = RouteAdmission::worker(
        RouteIdentity {
            owner: owner(),
            route: context.route.clone(),
            incarnation: NonZeroU64::new(7).unwrap(),
        },
        context.surface(),
    )
    .unwrap();
    descriptor.validate(&admission).unwrap();

    let renderer = create_launcher_context();
    let painted = paint_route(&renderer, &model.frame().unwrap(), 0.0, vec![]);
    let first = visible_label(&painted.output, "Item 0").unwrap();
    let unsectioned = visible_label(&painted.output, "Item 2").unwrap();
    assert!(unsectioned.top() > first.bottom());
    assert!((unsectioned.center().x - first.center().x).abs() < 1.0);

    model.apply(UiCommand::StandardHorizontal(true));
    assert_eq!(model.standard_host_state().selected, Some(target(1)));
    model.apply(UiCommand::SelectNext);
    assert_eq!(model.standard_host_state().selected, Some(target(3)));
    context.revision = NonZeroU64::new(12).unwrap();
    assert!(model.publish_standard_view(owner(), 7, ViewReply { context, descriptor }));
    model.apply(UiCommand::SelectPrevious);
    assert_eq!(model.standard_host_state().selected, Some(target(1)));
}

#[test]
fn stale_detail_links_keep_their_original_revision() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let old = open(&mut model, "grid", descriptor(1));
    let mut current = old.clone();
    current.revision = NonZeroU64::new(12).unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: current,
            descriptor: descriptor(1)
        }
    ));
    assert!(model
        .apply(UiCommand::StandardLink {
            context: old,
            url: "https://example.test/".into()
        })
        .is_none());
}

#[test]
fn actionless_route_is_a_real_keyboard_action_without_synthetic_id() {
    let mut model = LauncherViewModel::new();
    model.activate();
    open(&mut model, "grid", descriptor(2));
    model.apply(UiCommand::ShowActions);
    assert_eq!(
        model.action_panel.as_ref().unwrap().selected(),
        Some(&ActionIdentity::Actionless)
    );
    let Some(UiEffect::ExecuteStandard { executable, .. }) = model.apply(UiCommand::ActivateSelectedAction)
    else {
        panic!("actionless sheet did not execute");
    };
    assert!(executable.action.is_none());
}

#[test]
fn rendering_grid_uploads_validated_pixels_through_native_raster_cache() {
    let mut grid = (*descriptor(1)).clone();
    let StandardView::Grid(view) = &mut grid.view else {
        unreachable!()
    };
    Arc::make_mut(&mut view.collection.items)[0].image = Some(Arc::new(crikey_core::preview::PreviewImage {
        width: 1,
        height: 1,
        rgba: vec![20, 40, 60, 255],
    }));
    let mut model = LauncherViewModel::new();
    model.activate();
    open(&mut model, "grid", Arc::new(grid));
    let context = create_launcher_context();
    let frame = build_launcher_frame(
        &context,
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(720.0, 520.0),
            )),
            ..Default::default()
        },
        &model.frame().unwrap(),
    );
    assert!(frame
        .output
        .textures_delta
        .set
        .iter()
        .any(|(_, delta)| delta.image.size() == [1, 1]));
}

#[test]
fn event_state_is_projected_from_p3_not_mutable_renderer_selection() {
    let mut model = LauncherViewModel::new();
    model.activate();
    open(&mut model, "grid", descriptor(2));
    let mut renderer = model.frame().unwrap();
    renderer.selected = 1;
    assert_eq!(model.standard_host_state().selected, Some(target(0)));
    assert_eq!(renderer.selected, 1);
}

#[test]
fn detail_reuses_prepared_safe_blocks_and_emits_qualified_link_intent() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut view = (*descriptor(1)).clone();
    let detail = DetailView::prepare(
        crikey_core::PreviewContent {
            text: Some(crikey_core::PreviewText::Markdown(
                "[Safe](https://example.test/) with **prepared** text".into(),
            )),
            ..Default::default()
        },
        Some(target(0)),
    )
    .unwrap();
    let blocks = detail.blocks().clone();
    view.view = StandardView::Detail(detail);
    let context = open(&mut model, "detail", Arc::new(view));
    let surface = model.standard_surface().unwrap();
    let StandardView::Detail(detail) = &surface.descriptor.view else {
        unreachable!()
    };
    assert!(Arc::ptr_eq(&blocks, detail.blocks()));
    let Some(UiEffect::OpenStandardLink {
        context: qualified,
        url,
        ..
    }) = model.apply(UiCommand::StandardLink {
        context: context.clone(),
        url: "https://example.test/".into(),
    })
    else {
        panic!("link intent unavailable");
    };
    assert_eq!(qualified, context);
    assert_eq!(url, "https://example.test/");
}

fn paint_editor(
    context: &egui::Context,
    editor: &mut crate::typed_input::TypedEditor,
    input: Option<&InlineArguments>,
    events: Vec<egui::Event>,
) -> Option<TypedInputSubmission> {
    let mut submitted = None;
    let mut first = true;
    let mut raw = egui::RawInput {
        events,
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(720.0, 520.0),
        )),
        ..Default::default()
    };
    editor.prepare_input(context, &mut raw, input, None);
    let _ = context.run(raw, |context| {
        egui::CentralPanel::default().show(context, |ui| {
            if let Some(submission) = editor.draw(ui, input, &mut Vec::new(), first) {
                submitted = Some(submission);
            }
        });
        first = false;
    });
    submitted
}

#[test]
fn form_cover_back_and_undo_cannot_restore_password_buffer() {
    let mut form = (*descriptor(1)).clone();
    let key = ExecutableKey {
        target: target(0),
        action: None,
    };
    form.view = StandardView::Form(FormView { submit: key });
    let mut definitions = form.definitions.to_vec();
    let ActionMenuEntry::Action(binding) = &mut definitions[0].action_sections[0].entries[0] else {
        unreachable!()
    };
    binding.schema = Some(Arc::new(ArgumentSchema {
        fields: vec![ArgumentField {
            id: FieldId("password".into()),
            label: "Password".into(),
            required: true,
            placeholder: None,
            validation_message: None,
            kind: FieldKind::Password {
                min_bytes: 1,
                max_bytes: 128,
            },
        }],
    }));
    form.definitions = definitions.into();
    let form = Arc::new(form);
    let mut model = LauncherViewModel::new();
    model.activate();
    open(&mut model, "form", form.clone());
    let context = create_launcher_context();
    let mut editor = crate::typed_input::TypedEditor::default();
    let input = model.inline_arguments().unwrap().clone();
    assert!(paint_editor(
        &context,
        &mut editor,
        Some(&input),
        vec![egui::Event::Text("private-password".into())]
    )
    .is_none());
    model.apply(UiCommand::OpenSettings);
    paint_editor(&context, &mut editor, model.inline_arguments(), vec![]);
    model.apply(UiCommand::CloseSettings);
    let Some(NavigationRoute::Standard {
        owner: plugin,
        producer,
        route,
        ..
    }) = model.take_page_reopen()
    else {
        panic!("missing form restoration");
    };
    let request = model
        .open_standard_route(plugin, producer, StructuredRouteOutcome::Replace(route))
        .unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: ViewExecutionContext {
                route: request.route,
                session: request.session,
                revision: NonZeroU64::new(12).unwrap(),
            },
            descriptor: form
        }
    ));
    let keys = [
        (egui::Key::Z, egui::Modifiers::COMMAND),
        (egui::Key::Enter, egui::Modifiers::NONE),
    ]
    .into_iter()
    .map(|(key, modifiers)| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    })
    .collect();
    assert!(paint_editor(&context, &mut editor, model.inline_arguments(), keys).is_none());
}

fn text_schema() -> Arc<ArgumentSchema> {
    Arc::new(ArgumentSchema {
        fields: vec![ArgumentField {
            id: FieldId("name".into()),
            label: "Name".into(),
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
    })
}

#[test]
fn every_collection_selection_path_retires_the_previous_items_editor() {
    for command in 0..3 {
        let mut view = (*descriptor(5)).clone();
        let mut definitions = view.definitions.to_vec();
        let ActionMenuEntry::Action(binding) = &mut definitions[0].action_sections[0].entries[0] else {
            unreachable!()
        };
        binding.schema = Some(text_schema());
        view.definitions = definitions.into();
        let mut model = LauncherViewModel::new();
        model.activate();
        let context = open(&mut model, "grid", Arc::new(view));
        model.apply(UiCommand::StandardActivate {
            context: context.clone(),
            executable: ExecutableKey {
                target: target(0),
                action: None,
            },
        });
        assert!(model.inline_arguments().is_some());
        let command = match command {
            0 => UiCommand::StandardSelect {
                context,
                target: target(1),
            },
            1 => UiCommand::StandardHorizontal(true),
            _ => UiCommand::SelectNext,
        };
        model.apply(command);
        assert!(model.inline_arguments().is_none());
        assert!(model.standard_host_state().input.is_none());
        assert_ne!(model.standard_host_state().selected, Some(target(0)));
    }
}

#[test]
fn detail_and_form_reopen_without_collection_scroll_anchors() {
    for form in [false, true] {
        let mut view = (*descriptor(1)).clone();
        view.view = if form {
            let mut definitions = view.definitions.to_vec();
            let ActionMenuEntry::Action(binding) = &mut definitions[0].action_sections[0].entries[0] else {
                unreachable!()
            };
            binding.schema = Some(text_schema());
            view.definitions = definitions.into();
            StandardView::Form(FormView {
                submit: ExecutableKey {
                    target: target(0),
                    action: None,
                },
            })
        } else {
            StandardView::Detail(
                DetailView::prepare(
                    crikey_core::PreviewContent {
                        text: Some(crikey_core::PreviewText::Plain("Detail".into())),
                        ..Default::default()
                    },
                    Some(target(0)),
                )
                .unwrap(),
            )
        };
        let mut model = LauncherViewModel::new();
        model.activate();
        open(&mut model, "targeted", Arc::new(view));
        assert!(model
            .standard_refresh_request(ViewRefreshReason::Explicit)
            .unwrap()
            .scroll
            .is_none());
        model.apply(UiCommand::OpenSettings);
        model.apply(UiCommand::CloseSettings);
        let Some(NavigationRoute::Standard {
            owner: plugin,
            producer,
            route,
            ..
        }) = model.take_page_reopen()
        else {
            panic!("missing targeted route");
        };
        let request = model
            .open_standard_route(plugin, producer, StructuredRouteOutcome::Replace(route))
            .unwrap();
        assert!(request.scroll.is_none());
    }
}

#[test]
fn superseded_revision_adoption_preserves_latest_p3_intent_without_publishing_intermediate_rows() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "grid", descriptor(5));
    model.apply(UiCommand::SetQuery("latest query".into()));
    model.apply(UiCommand::StandardHorizontal(true));
    let expected = model.standard_host_state();
    let rows = model.rows.clone();
    let mut intermediate = (*descriptor(1)).clone();
    intermediate.title = "Superseded title".into();
    context.revision = NonZeroU64::new(12).unwrap();
    assert!(model.adopt_standard_revision(
        &owner(),
        7,
        ViewReply {
            context: context.clone(),
            descriptor: Arc::new(intermediate)
        }
    ));
    assert!(Arc::ptr_eq(&rows, &model.rows));
    assert_eq!(model.query, "latest query");
    assert_eq!(model.standard_host_state(), expected);
    let frame = model.frame().unwrap();
    assert!(frame.navigation.standard_refresh_pending);
    assert_ne!(frame.navigation.title.as_ref(), "Superseded title");
    assert!(model.apply(UiCommand::ExecuteDefault).is_none());
    let request = model.standard_refresh_request(ViewRefreshReason::Query).unwrap();
    assert_eq!(request.previous_revision, Some(context.revision));
    assert_eq!(request.query, "latest query");
    assert_eq!(request.state, Some(expected));
    model.apply(UiCommand::OpenSettings);
    model.apply(UiCommand::CloseSettings);
    assert_ne!(
        model.frame().unwrap().navigation.title.as_ref(),
        "Superseded title"
    );
}

fn input_events(events: Vec<egui::Event>) -> egui::RawInput {
    egui::RawInput {
        events,
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(720.0, 640.0),
        )),
        ..Default::default()
    }
}

fn press(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

pub(crate) fn apply_standard_frame_commands(
    model: &mut LauncherViewModel,
    commands: Vec<UiCommand>,
) -> Vec<UiEffect> {
    let mut effects = Vec::new();
    for command in commands {
        match model.apply(command) {
            Some(UiEffect::InputBatch {
                continuation,
                commands,
            }) => {
                effects.extend(apply_standard_frame_commands(model, commands));
                if let Some(token) = continuation {
                    model.finish_input_batch(token);
                }
            }
            Some(effect) => effects.push(effect),
            None => {}
        }
    }
    effects
}

#[test]
fn standard_action_search_and_arrows_precede_same_frame_enter() {
    for case in 0..3 {
        let mut descriptor = (*descriptor(1)).clone();
        let mut definitions = descriptor.definitions.to_vec();
        definitions[0].actionless_policy = None;
        definitions[0].item.actions = [("alpha", "Alpha"), ("beta", "Beta")]
            .into_iter()
            .map(|(id, label)| crikey_core::Action {
                action_id: ActionId(id.into()),
                label: label.into(),
                description: String::new(),
                applicable_categories: vec![],
                icon_reference: None,
                execution_policy: ExecutionPolicy::Plugin,
            })
            .collect();
        definitions[0].primary_action = Some(ActionId("alpha".into()));
        definitions[0].action_sections[0].entries = ["alpha", "beta"]
            .into_iter()
            .map(|id| {
                ActionMenuEntry::Action(ExecutablePresentation {
                    action: Some(ActionId(id.into())),
                    schema: None,
                    shortcut: None,
                    destructive: false,
                })
            })
            .collect();
        descriptor.definitions = definitions.into();
        let mut model = LauncherViewModel::new();
        model.activate();
        let context = open(&mut model, "actions", Arc::new(descriptor));
        model.apply(UiCommand::ShowActions);
        let view = model.frame().unwrap();
        let renderer = create_launcher_context();
        let _ = build_launcher_frame(&renderer, input_events(vec![]), &view);
        let events = match case {
            0 => vec![egui::Event::Text("Beta".into()), press(egui::Key::Enter)],
            1 => vec![press(egui::Key::ArrowDown), press(egui::Key::Enter)],
            _ => vec![press(egui::Key::Enter), egui::Event::Text("Beta".into())],
        };
        let mut current = view;
        let mut effects = Vec::new();
        let mut observed_commands = String::new();
        for turn in 0..4 {
            let frame = build_launcher_frame(
                &renderer,
                input_events(if turn == 0 { events.clone() } else { vec![] }),
                &current,
            );
            observed_commands.push_str(&format!("{:?}", frame.commands));
            if turn == 0 && case != 2 {
                assert!(frame
                    .commands
                    .iter()
                    .any(|command| matches!(command, UiCommand::ApplyInputBatch { .. })));
            }
            effects.extend(apply_standard_frame_commands(&mut model, frame.commands));
            if let Some(next) = model.frame() {
                current = next;
            }
        }
        assert_eq!(
            effects,
            vec![UiEffect::ExecuteStandard {
                owner: owner(),
                context,
                executable: ExecutableKey {
                    target: target(0),
                    action: Some(ActionId(if case == 2 { "alpha" } else { "beta" }.into())),
                },
            }],
            "ordered case {case}; commands: {observed_commands}"
        );
    }
}

#[test]
fn standard_input_checkpoint_rejects_replaced_revision_before_any_command() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "checkpoint", descriptor(1));
    let source = Arc::new(ActionInputCheckpoint::of(&model.frame().unwrap()));
    context.revision = NonZeroU64::new(12).unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context,
            descriptor: descriptor(1),
        }
    ));
    assert!(model
        .apply(UiCommand::ApplyInputBatch {
            continuation: Some(97),
            source,
            commands: vec![UiCommand::SetQuery("stale".into()), UiCommand::ExecuteDefault],
        })
        .is_none());
    assert_eq!(model.query, "");
    let receipt = model.frame().unwrap().input_receipt.unwrap();
    assert_eq!(receipt.token, 97);
    assert!(!receipt.accepted);
}

#[test]
fn standard_input_receipt_pins_poststate_and_drops_old_tail_after_refresh() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "receipt", descriptor(1));
    model.apply(UiCommand::ShowActions);
    let view = model.frame().unwrap();
    let renderer = create_launcher_context();
    let _ = build_launcher_frame(&renderer, input_events(vec![]), &view);
    let frame = build_launcher_frame(
        &renderer,
        input_events(vec![
            press(egui::Key::ArrowDown),
            egui::Event::Text("stale".into()),
            press(egui::Key::Enter),
        ]),
        &view,
    );
    assert!(apply_standard_frame_commands(&mut model, frame.commands).is_empty());
    let acknowledged = model.frame().unwrap();
    let receipt = acknowledged.input_receipt.as_ref().unwrap();
    assert!(receipt.accepted);
    assert_eq!(receipt.owner, ActionInputCheckpoint::of(&acknowledged));
    context.revision = NonZeroU64::new(12).unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context,
            descriptor: descriptor(1),
        }
    ));
    model.apply(UiCommand::ShowActions);
    let refreshed = model.frame().unwrap();
    let frame = build_launcher_frame(
        &renderer,
        input_events(vec![egui::Event::Text("fresh".into())]),
        &refreshed,
    );
    assert!(apply_standard_frame_commands(&mut model, frame.commands).is_empty());
    assert_eq!(model.action_panel.as_ref().unwrap().query(), "fresh");
}

#[test]
fn visible_detail_texture_survives_repaint_and_retires_on_nonimage_or_grid_transition() {
    for grid in [false, true] {
        let mut image_detail = (*descriptor(1)).clone();
        image_detail.view = StandardView::Detail(
            DetailView::prepare(
                crikey_core::PreviewContent {
                    image: Some(crikey_core::preview::PreviewImage {
                        width: 1,
                        height: 1,
                        rgba: vec![9, 27, 81, 255],
                    }),
                    ..Default::default()
                },
                None,
            )
            .unwrap(),
        );
        let mut model = LauncherViewModel::new();
        model.activate();
        let mut context = open(&mut model, "image", Arc::new(image_detail));
        let renderer = create_launcher_context();
        let visible = model.frame().unwrap();
        let first = build_launcher_frame(&renderer, input_events(vec![]), &visible);
        let image = first
            .output
            .textures_delta
            .set
            .iter()
            .find(|(_, delta)| delta.image.size() == [1, 1])
            .map(|(id, _)| *id)
            .expect("visible detail raster");
        let repaint = build_launcher_frame(&renderer, input_events(vec![]), &visible);
        assert!(
            !repaint.output.textures_delta.free.contains(&image),
            "a visible image must keep its texture lease"
        );
        let mut replacement = (*descriptor(1)).clone();
        if !grid {
            replacement.view = StandardView::Detail(
                DetailView::prepare(
                    crikey_core::PreviewContent {
                        text: Some(crikey_core::PreviewText::Plain("No image".into())),
                        ..Default::default()
                    },
                    Some(target(0)),
                )
                .unwrap(),
            );
        }
        context.revision = NonZeroU64::new(12).unwrap();
        assert!(model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context,
                descriptor: Arc::new(replacement)
            }
        ));
        let replacement = model.frame().unwrap();
        assert!(!replacement.rows.is_empty());
        let retired = build_launcher_frame(&renderer, input_events(vec![]), &replacement);
        assert!(
            retired.output.textures_delta.free.contains(&image),
            "non-image content must release the old texture lease"
        );
    }
}

#[test]
fn intermediate_revision_adoption_preserves_nonsecret_drafts_until_exact_schema_reconciliation() {
    use crikey_core::structured_arguments::NonSecretValue;
    for schema_changed in [false, true] {
        let mut view = (*descriptor(2)).clone();
        let mut definitions = view.definitions.to_vec();
        let ActionMenuEntry::Action(binding) = &mut definitions[0].action_sections[0].entries[0] else {
            unreachable!()
        };
        binding.schema = Some(text_schema());
        view.definitions = definitions.into();
        let view = Arc::new(view);
        let mut model = LauncherViewModel::new();
        model.activate();
        let mut context = open(&mut model, "draft", view.clone());
        let executable = ExecutableKey {
            target: target(0),
            action: None,
        };
        model.apply(UiCommand::StandardActivate {
            context: context.clone(),
            executable: executable.clone(),
        });
        let revision = model.inline_arguments().unwrap().revision;
        model.apply(UiCommand::SetTypedDraft {
            revision,
            draft_revision: 1,
            draft: [(
                FieldId("name".into()),
                NonSecretValue::Text("latest draft".into()),
            )]
            .into_iter()
            .collect(),
        });
        let draft = model.inline_arguments().unwrap().draft.clone();
        model.set_standard_refresh_pending(true);
        context.revision = NonZeroU64::new(12).unwrap();
        assert!(model.adopt_standard_revision(
            &owner(),
            7,
            ViewReply {
                context: context.clone(),
                descriptor: view.clone()
            }
        ));
        assert!(Arc::ptr_eq(&draft, &model.inline_arguments().unwrap().draft));
        assert_eq!(
            model
                .standard_refresh_request(ViewRefreshReason::Explicit)
                .unwrap()
                .state
                .unwrap()
                .input,
            Some(executable)
        );
        let mut final_view = (*view).clone();
        if schema_changed {
            let mut definitions = final_view.definitions.to_vec();
            let ActionMenuEntry::Action(binding) = &mut definitions[0].action_sections[0].entries[0] else {
                unreachable!()
            };
            let mut schema = (*text_schema()).clone();
            let FieldKind::Text { max_bytes, .. } = &mut schema.fields[0].kind else {
                unreachable!()
            };
            *max_bytes = 64;
            binding.schema = Some(Arc::new(schema));
            final_view.definitions = definitions.into();
        }
        context.revision = NonZeroU64::new(13).unwrap();
        assert!(model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context,
                descriptor: Arc::new(final_view)
            }
        ));
        let restored = &model.inline_arguments().unwrap().draft;
        assert_eq!(
            restored.values.contains_key(&FieldId("name".into())),
            !schema_changed
        );
        assert!(!model.frame().unwrap().navigation.standard_refresh_pending);
    }
}

#[test]
fn third_refresh_intent_keeps_b_when_intermediate_a_reply_omits_b() {
    let presented = descriptor(3);
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "three-intents", presented.clone());
    model.apply(UiCommand::SetQuery("A refresh".into()));
    let request_a = model.standard_refresh_request(ViewRefreshReason::Query).unwrap();
    assert_eq!(request_a.state.unwrap().selected, Some(target(0)));

    model.apply(UiCommand::StandardHorizontal(true));
    assert_eq!(model.standard_host_state().selected, Some(target(1)));
    context.revision = NonZeroU64::new(12).unwrap();
    assert!(model.adopt_standard_revision(
        &owner(),
        7,
        ViewReply {
            context: context.clone(),
            descriptor: descriptor(1),
        }
    ));
    let surface = model.standard_surface().unwrap();
    assert!(Arc::ptr_eq(&presented, &surface.descriptor));
    assert!(surface.admitted_descriptor.definition(&target(1)).is_none());
    let request_b = model
        .standard_refresh_request(ViewRefreshReason::Selection)
        .unwrap();
    assert_eq!(request_b.previous_revision, Some(context.revision));
    assert_eq!(request_b.state.unwrap().selected, Some(target(1)));

    // B's refresh is still in flight when the third intent arrives.
    model.apply(UiCommand::SetQuery("third query".into()));
    assert_eq!(model.standard_host_state().selected, Some(target(1)));
    assert!(model.apply(UiCommand::ExecuteDefault).is_none());
    context.revision = NonZeroU64::new(13).unwrap();
    assert!(model.adopt_standard_revision(
        &owner(),
        7,
        ViewReply {
            context: context.clone(),
            descriptor: descriptor(3),
        }
    ));
    let request_c = model.standard_refresh_request(ViewRefreshReason::Query).unwrap();
    assert_eq!(request_c.previous_revision, Some(context.revision));
    assert_eq!(request_c.query, "third query");
    assert_eq!(request_c.state.unwrap().selected, Some(target(1)));
    assert!(model.frame().unwrap().navigation.standard_refresh_pending);

    context.revision = NonZeroU64::new(14).unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context,
            descriptor: descriptor(3)
        }
    ));
    let surface = model.standard_surface().unwrap();
    assert!(Arc::ptr_eq(&surface.descriptor, &surface.admitted_descriptor));
    assert_eq!(model.query, "third query");
    assert_eq!(model.standard_host_state().selected, Some(target(1)));
    assert!(!model.frame().unwrap().navigation.standard_refresh_pending);
}

#[test]
fn intermediate_descriptor_and_presentation_share_one_atomic_retention_budget() {
    let large = || {
        let mut view = (*descriptor(1)).clone();
        view.title = String::with_capacity(navigation::MAX_NAVIGATION_BYTES / 2 + 1024);
        view.title.push_str("Large");
        Arc::new(view)
    };
    let presentation = large();
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "budget", presentation.clone());
    let mut entry = model.capture_entry();
    entry.admitted_descriptor = None;
    let mut duplicate = entry.clone();
    duplicate.admitted_descriptor = Some(presentation);
    let baseline = navigation::retained_bytes(std::iter::once(&entry));
    assert!(baseline > navigation::MAX_NAVIGATION_BYTES / 2);
    assert!(baseline < navigation::MAX_NAVIGATION_BYTES);
    assert!(navigation::retained_bytes(std::iter::once(&duplicate)) < navigation::MAX_NAVIGATION_BYTES);
    model.set_standard_refresh_pending(true);
    context.revision = NonZeroU64::new(12).unwrap();
    assert!(!model.adopt_standard_revision(
        &owner(),
        7,
        ViewReply {
            context,
            descriptor: large()
        }
    ));
    assert!(model.standard_surface().is_none());
    assert!(model.frame().unwrap().navigation.unavailable.is_some());
}

#[test]
fn pending_refresh_releases_unpainted_grid_rasters() {
    let mut grid = (*descriptor(1)).clone();
    let StandardView::Grid(view) = &mut grid.view else {
        unreachable!()
    };
    Arc::make_mut(&mut view.collection.items)[0].image = Some(Arc::new(crikey_core::preview::PreviewImage {
        width: 1,
        height: 1,
        rgba: vec![12, 34, 56, 255],
    }));
    let mut model = LauncherViewModel::new();
    model.activate();
    open(&mut model, "pending-image", Arc::new(grid));
    let renderer = create_launcher_context();
    let first = build_launcher_frame(&renderer, input_events(vec![]), &model.frame().unwrap());
    let image = first
        .output
        .textures_delta
        .set
        .iter()
        .find(|(_, delta)| delta.image.size() == [1, 1])
        .map(|(id, _)| *id)
        .expect("visible grid raster");
    model.apply(UiCommand::SetQuery("refresh".into()));
    let pending = build_launcher_frame(&renderer, input_events(vec![]), &model.frame().unwrap());
    assert!(pending.output.textures_delta.free.contains(&image));
}

#[test]
fn empty_scope_refresh_has_no_out_of_scope_scroll_or_selection() {
    let mut view = (*descriptor(1)).clone();
    let StandardView::Grid(grid) = &mut view.view else {
        unreachable!()
    };
    grid.collection.scopes = ["visible", "empty"]
        .map(|id| crikey_core::result_presentation::Scope {
            id: crikey_core::result_presentation::ScopeId(id.into()),
            label: id.into(),
        })
        .into();
    Arc::make_mut(&mut grid.collection.items)[0].scopes =
        vec![crikey_core::result_presentation::ScopeId("visible".into())];
    let view = Arc::new(view);
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "scopes", view.clone());
    let empty = model
        .scope_choices
        .iter()
        .find(|scope| scope.label == "empty")
        .unwrap()
        .identity
        .clone();
    model.apply(UiCommand::SetScope(Some(empty.clone())));
    let request = model.standard_refresh_request(ViewRefreshReason::Scope).unwrap();
    assert!(request.scroll.is_none());
    let state = request.state.as_ref().unwrap();
    assert_eq!(state.scope.as_ref(), Some(&empty.id));
    assert!(state.selected.is_none());
    assert!(state.input.is_none());
    context.revision = NonZeroU64::new(12).unwrap();
    let reply = ViewReply {
        context: context.clone(),
        descriptor: view,
    };
    let admission = RouteAdmission::worker(
        RouteIdentity {
            owner: owner(),
            route: context.route.clone(),
            incarnation: NonZeroU64::new(7).unwrap(),
        },
        context.surface(),
    )
    .unwrap();
    reply.validate(&request, context.revision, &admission).unwrap();
    assert!(model.publish_standard_view(owner(), 7, reply));
    let frame = model.frame().unwrap();
    assert!(frame.rows.is_empty());
    assert!(frame.navigation.unavailable.is_none());
    assert_eq!(
        frame
            .navigation
            .selected_scope
            .as_ref()
            .map(|scope| (&scope.owner, &scope.id)),
        Some((&empty.owner, &empty.id))
    );
    assert!(model.apply(UiCommand::ExecuteDefault).is_none());
}

fn paint_restored_editor(
    context: &egui::Context,
    editor: &mut crate::typed_input::TypedEditor,
    model: &mut LauncherViewModel,
    frame: &mut ViewModel,
    events: Vec<egui::Event>,
) -> (Option<TypedInputSubmission>, egui::FullOutput) {
    if let Some(current) = model.frame() {
        *frame = current;
    }
    let mut submitted = None;
    let mut commands = Vec::new();
    let mut first = true;
    let mut raw = input_events(events);
    editor.prepare_input(
        context,
        &mut raw,
        frame.navigation.inline_arguments.as_ref(),
        None,
    );
    let output = context.run(raw, |context| {
        egui::CentralPanel::default().show(context, |ui| {
            if let Some(value) = editor.draw(
                ui,
                frame.navigation.inline_arguments.as_ref(),
                &mut commands,
                first,
            ) {
                submitted = Some(value);
            }
        });
        first = false;
    });
    for command in commands {
        model.apply(command);
    }
    (submitted, output)
}

fn click_password(output: &egui::FullOutput) -> Vec<egui::Event> {
    let position = output
        .shapes
        .iter()
        .find_map(|shape| {
            let egui::epaint::Shape::Text(text) = &shape.shape else {
                return None;
            };
            (text.galley.text() == "Enter password")
                .then(|| text.galley.rect.translate(text.pos.to_vec2()).center())
        })
        .expect("empty password control");
    vec![
        egui::Event::PointerMoved(position),
        egui::Event::PointerButton {
            pos: position,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: position,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]
}

#[test]
fn form_settings_back_then_hide_resume_password_undo_preserves_nonsecret_draft() {
    use crikey_core::structured_arguments::{NonSecretValue, StructuredValue};
    let mut form = (*descriptor(1)).clone();
    form.view = StandardView::Form(FormView {
        submit: ExecutableKey {
            target: target(0),
            action: None,
        },
    });
    let mut fields = text_schema().fields.clone();
    fields.push(ArgumentField {
        id: FieldId("password".into()),
        label: "Password".into(),
        required: true,
        placeholder: None,
        validation_message: None,
        kind: FieldKind::Password {
            min_bytes: 1,
            max_bytes: 128,
        },
    });
    let definitions = Arc::make_mut(&mut form.definitions);
    let ActionMenuEntry::Action(binding) = &mut definitions[0].action_sections[0].entries[0] else {
        unreachable!()
    };
    binding.schema = Some(Arc::new(ArgumentSchema { fields }));
    let form = Arc::new(form);
    let mut model = LauncherViewModel::new();
    model.set_resume_delay(std::time::Duration::from_secs(60));
    model.activate();
    open(&mut model, "form", form.clone());
    let context = create_launcher_context();
    let mut editor = crate::typed_input::TypedEditor::default();
    let mut frame = model.frame().unwrap();
    let (_, output) = paint_restored_editor(
        &context,
        &mut editor,
        &mut model,
        &mut frame,
        vec![egui::Event::Text("native-route-user".into())],
    );
    paint_restored_editor(
        &context,
        &mut editor,
        &mut model,
        &mut frame,
        click_password(&output),
    );
    paint_restored_editor(
        &context,
        &mut editor,
        &mut model,
        &mut frame,
        vec![egui::Event::Text("before-cover".into())],
    );
    for (revision, hide) in [(12, false), (13, true)] {
        let retired = model.inline_arguments().unwrap().clone();
        if hide {
            model.dismiss();
            editor.clear(); // Native hide retires the live move-only editor.
            model.activate();
        } else {
            model.apply(UiCommand::OpenSettings);
            paint_restored_editor(&context, &mut editor, &mut model, &mut frame, vec![]);
            model.apply(UiCommand::CloseSettings);
        }
        let Some(NavigationRoute::Standard {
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
        let pending = model.frame().unwrap();
        assert!(pending.navigation.inline_arguments.is_none());
        assert!(!model.accepts_typed_input(retired.revision, retired.view, retired.generation));
        frame = pending;
        let undo = egui::Event::Key {
            key: egui::Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        assert!(
            paint_restored_editor(&context, &mut editor, &mut model, &mut frame, vec![undo.clone()])
                .0
                .is_none()
        );
        // A queued retired editor update must not overwrite restoration intent.
        model.apply(UiCommand::SetTypedDraft {
            revision: retired.revision,
            draft_revision: retired.draft_revision + 1,
            draft: Default::default(),
        });
        assert_eq!(
            model
                .inline_arguments()
                .unwrap()
                .draft
                .values
                .get(&FieldId("name".into())),
            Some(&NonSecretValue::Text("native-route-user".into()))
        );
        assert!(model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context: ViewExecutionContext {
                    route: request.route,
                    session: request.session,
                    revision: NonZeroU64::new(revision).unwrap()
                },
                descriptor: form.clone(),
            }
        ));
        let (_, output) = paint_restored_editor(&context, &mut editor, &mut model, &mut frame, vec![]);
        paint_restored_editor(
            &context,
            &mut editor,
            &mut model,
            &mut frame,
            click_password(&output),
        );
        paint_restored_editor(&context, &mut editor, &mut model, &mut frame, vec![undo]);
        assert!(
            paint_restored_editor(
                &context,
                &mut editor,
                &mut model,
                &mut frame,
                vec![press(egui::Key::Enter)]
            )
            .0
            .is_none(),
            "Undo must not revive the retired password"
        );
        assert_eq!(
            model
                .inline_arguments()
                .unwrap()
                .draft
                .values
                .get(&FieldId("name".into())),
            Some(&NonSecretValue::Text("native-route-user".into()))
        );
        paint_restored_editor(
            &context,
            &mut editor,
            &mut model,
            &mut frame,
            vec![egui::Event::Text("replacement-password".into())],
        );
    }
    let submitted = paint_restored_editor(
        &context,
        &mut editor,
        &mut model,
        &mut frame,
        vec![press(egui::Key::Enter)],
    )
    .0
    .unwrap();
    assert!(matches!(submitted.values.0.get(&FieldId("name".into())),
        Some(StructuredValue::NonSecret(NonSecretValue::Text(name))) if name == "native-route-user"));
    assert!(matches!(submitted.values.0.get(&FieldId("password".into())),
        Some(StructuredValue::Password(password)) if password.expose_plaintext() == "replacement-password"));
}

#[test]
fn successful_filtered_reply_reconciles_removed_selection_editor_and_anchor_without_first_item_fallback() {
    for query in [false, true] {
        let mut initial = (*descriptor(2)).clone();
        for definition in Arc::make_mut(&mut initial.definitions) {
            let ActionMenuEntry::Action(binding) = &mut definition.action_sections[0].entries[0] else {
                unreachable!()
            };
            binding.schema = Some(text_schema());
        }
        let initial = Arc::new(initial);
        let mut model = LauncherViewModel::new();
        model.activate();
        let mut context = open(&mut model, "filter", initial.clone());
        model.apply(UiCommand::StandardHorizontal(true));
        context.revision = NonZeroU64::new(12).unwrap();
        assert!(model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context: context.clone(),
                descriptor: initial
            }
        ));
        model.apply(UiCommand::StandardActivate {
            context: context.clone(),
            executable: ExecutableKey {
                target: target(1),
                action: None,
            },
        });
        assert!(model.inline_arguments().is_some());
        model.apply(UiCommand::SetLogicalScroll {
            view: model.view().unwrap().0,
            scroll: LogicalScroll { row: 1, offset: 33.0 },
        });
        if query {
            model.apply(UiCommand::SetQuery("filtered".into()));
        } else {
            model.set_standard_refresh_pending(true);
        }
        let request = model.standard_refresh_request(ViewRefreshReason::Query).unwrap();
        assert_eq!(request.state.as_ref().unwrap().selected, Some(target(1)));
        assert_eq!(request.scroll.as_ref().unwrap().item, target(1));
        if !query {
            assert!(request.state.as_ref().unwrap().input.is_some());
        }
        context.revision = NonZeroU64::new(13).unwrap();
        let reply = ViewReply {
            context: context.clone(),
            descriptor: descriptor(1),
        };
        let admission = RouteAdmission::worker(
            RouteIdentity {
                owner: owner(),
                route: context.route.clone(),
                incarnation: NonZeroU64::new(7).unwrap(),
            },
            context.surface(),
        )
        .unwrap();
        reply.validate(&request, context.revision, &admission).unwrap();
        assert!(model.publish_standard_view(owner(), 7, reply));
        assert_eq!(model.standard_host_state().selected, None);
        assert!(model.inline_arguments().is_none());
        assert_eq!(model.navigation_scroll, LogicalScroll::default());
        assert!(model.apply(UiCommand::ExecuteDefault).is_none());
        assert_eq!(model.frame().unwrap().selected, usize::MAX);
        model.apply(UiCommand::OpenSettings);
        model.apply(UiCommand::CloseSettings);
        let Some(NavigationRoute::Standard {
            owner: plugin,
            producer,
            route,
            ..
        }) = model.take_page_reopen()
        else {
            panic!("missing filtered route")
        };
        let reopened = model
            .open_standard_route(plugin, producer, StructuredRouteOutcome::Replace(route))
            .unwrap();
        assert!(reopened.state.as_ref().unwrap().selected.is_none());
        assert!(model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context: ViewExecutionContext {
                    route: reopened.route,
                    session: reopened.session,
                    revision: NonZeroU64::new(14).unwrap()
                },
                descriptor: descriptor(1),
            }
        ));
        assert!(model.standard_host_state().selected.is_none());
        assert!(model.apply(UiCommand::ExecuteDefault).is_none());
        model.apply(UiCommand::StandardHorizontal(true));
        assert_eq!(model.standard_host_state().selected, Some(target(0)));
    }
}

#[test]
fn retired_explicit_scope_stays_unavailable_after_otherwise_valid_reply() {
    let mut initial = (*descriptor(1)).clone();
    let StandardView::Grid(grid) = &mut initial.view else {
        unreachable!()
    };
    grid.collection.scopes = vec![crikey_core::result_presentation::Scope {
        id: crikey_core::result_presentation::ScopeId("chosen".into()),
        label: "Chosen".into(),
    }];
    Arc::make_mut(&mut grid.collection.items)[0].scopes =
        vec![crikey_core::result_presentation::ScopeId("chosen".into())];
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "scoped", Arc::new(initial));
    let scope = model.scope_choices[0].identity.clone();
    model.apply(UiCommand::SetScope(Some(scope.clone())));
    let request = model.standard_refresh_request(ViewRefreshReason::Scope).unwrap();
    context.revision = NonZeroU64::new(12).unwrap();
    let reply = ViewReply {
        context: context.clone(),
        descriptor: descriptor(1),
    };
    let admission = RouteAdmission::worker(
        RouteIdentity {
            owner: owner(),
            route: context.route.clone(),
            incarnation: NonZeroU64::new(7).unwrap(),
        },
        context.surface(),
    )
    .unwrap();
    reply.validate(&request, context.revision, &admission).unwrap();
    assert!(!model.publish_standard_view(owner(), 7, reply));
    let frame = model.frame().unwrap();
    assert_eq!(frame.navigation.selected_scope, Some(scope));
    assert!(frame.navigation.unavailable.is_some());
    assert!(model.apply(UiCommand::ExecuteDefault).is_none());
    model.apply(UiCommand::OpenSettings);
    assert!(model.is_settings_open());
}
#[test]
fn actual_collection_renderer_preserves_type_to_search_caret_and_ordered_spatial_return() {
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut reply_context = open(&mut model, "focus-grid", descriptor(6));
    let mut view = model.frame().unwrap();
    let lifetime = view.navigation.focus_lifetime;
    let context = crate::create_launcher_context();
    let mut time = 0.0;
    let mut draw = |view: &crate::ViewModel, events| {
        time += 0.05;
        crate::build_launcher_frame(
            &context,
            egui::RawInput {
                focused: true,
                time: Some(time),
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 520.0),
                )),
                ..Default::default()
            },
            view,
        )
    };
    let key = |key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    draw(&view, vec![]);
    draw(&view, vec![]);
    let spatial = draw(&view, vec![key(egui::Key::ArrowRight), key(egui::Key::ArrowDown)]);
    assert!(apply_standard_frame_commands(&mut model, spatial.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Selection)));
    assert_eq!(model.standard_selected_target(), Some(target(1)));
    view = model.frame().unwrap();
    assert!(view
        .input_receipt
        .as_ref()
        .is_some_and(|receipt| receipt.accepted));
    let continued = draw(&view, vec![]);
    assert!(apply_standard_frame_commands(&mut model, continued.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Selection)));
    assert_eq!(model.standard_selected_target(), Some(target(4)));
    view = model.frame().unwrap();
    let typed = draw(&view, vec![egui::Event::Text("ab".into())]);
    assert!(apply_standard_frame_commands(&mut model, typed.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Query)));
    assert_eq!(model.query, "ab");
    let pending = model.frame().unwrap();
    assert!(pending.navigation.standard_refresh_pending);
    assert!(
        pending.navigation.standard.is_some(),
        "the real refresh retains the admitted surface"
    );
    let request = model.standard_refresh_request(ViewRefreshReason::Query).unwrap();
    assert_eq!(request.mode, ViewRequestMode::Refresh);
    assert_eq!(request.query, "ab");
    assert_eq!(request.session, reply_context.session);
    draw(&pending, vec![]);
    reply_context.revision = NonZeroU64::new(12).unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: reply_context.clone(),
            descriptor: descriptor(6),
        }
    ));
    view = model.frame().unwrap();
    assert_eq!(view.navigation.focus_lifetime, lifetime);
    assert_ne!(view.navigation.restoration, pending.navigation.restoration);
    let caret = draw(&view, vec![key(egui::Key::ArrowLeft)]);
    assert!(apply_standard_frame_commands(&mut model, caret.commands).is_empty());
    assert_eq!(model.standard_selected_target(), Some(target(4)));
    assert_eq!(model.query, "ab");
    let typed = draw(&view, vec![egui::Event::Text("Z".into())]);
    assert!(apply_standard_frame_commands(&mut model, typed.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Query)));
    assert_eq!(model.query, "aZb");
    view = model.frame().unwrap();
    let returned = draw(&view, vec![key(egui::Key::ArrowDown), key(egui::Key::ArrowRight)]);
    assert!(apply_standard_frame_commands(&mut model, returned.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Selection)));
    // Down clamps on the last row; the retained Right then reaches its final column.
    assert_eq!(model.standard_selected_target(), Some(target(4)));
    view = model.frame().unwrap();
    assert!(view
        .input_receipt
        .as_ref()
        .is_some_and(|receipt| receipt.accepted));
    let continued = draw(&view, vec![]);
    assert!(apply_standard_frame_commands(&mut model, continued.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Selection)));
    assert_eq!(model.standard_selected_target(), Some(target(5)));
    view = model.frame().unwrap();
    let typed = draw(&view, vec![egui::Event::Text("!".into())]);
    assert!(apply_standard_frame_commands(&mut model, typed.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Query)));
    assert_eq!(model.query, "aZ!b");
    model.apply(UiCommand::OpenSettings);
    model.apply(UiCommand::CloseSettings);
    let Some(NavigationRoute::Standard {
        owner: plugin,
        producer,
        route,
        ..
    }) = model.take_page_reopen()
    else {
        panic!("the covered collection has a real history reopen request");
    };
    let request = model
        .open_standard_route(plugin, producer, StructuredRouteOutcome::Replace(route))
        .unwrap();
    let restored_context = ViewExecutionContext {
        route: request.route,
        session: request.session,
        revision: NonZeroU64::new(11).unwrap(),
    };
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: restored_context.clone(),
            descriptor: descriptor(6),
        }
    ));
    assert_eq!(
        restored_context.session.logical_view,
        reply_context.session.logical_view
    );
    let restored = model.frame().unwrap();
    assert_ne!(restored.navigation.focus_lifetime, lifetime);
    draw(&restored, vec![]);
    let moved = draw(&restored, vec![key(egui::Key::ArrowRight)]);
    assert!(apply_standard_frame_commands(&mut model, moved.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Selection)));
    assert_eq!(model.standard_selected_target(), Some(target(5)));
    assert_eq!(model.query, "aZ!b");
    let mut refreshed_context = restored_context;
    refreshed_context.revision = NonZeroU64::new(12).unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: refreshed_context.clone(),
            descriptor: descriptor(6),
        }
    ));
    let refreshed = model.frame().unwrap();
    let activated = draw(&refreshed, vec![key(egui::Key::Enter)]);
    assert_eq!(
        apply_standard_frame_commands(&mut model, activated.commands),
        vec![UiEffect::ExecuteStandard {
            owner: owner(),
            context: refreshed_context,
            executable: ExecutableKey {
                target: target(5),
                action: None
            },
        }]
    );
}
#[test]
fn collection_action_command_editor_enter_never_executes_the_selected_action() {
    let mut model = LauncherViewModel::new();
    model.activate();
    open(&mut model, "managed-grid", descriptor(6));
    let mut command = model.frame().unwrap().rows[0].clone();
    let reference = crikey_core::CommandRef {
        provider_id: owner(),
        command_id: "managed-command".into(),
    };
    command.target = crate::ActionTarget::Command(reference.clone());
    command.label = "Managed command".into();
    command.command_state = Some(crate::CommandRowState {
        registry_revision: 4,
        preference_revision: 7,
        available: true,
        unavailable_reason: None,
        favorite: None,
        favorite_count: 0,
        hidden: false,
        fallback: None,
        fallback_count: 0,
        aliases: vec!["saved alias".into()],
        hotkey: None,
        argument_policy: ArgumentPolicy::Forbidden,
        argument: None,
        ranking_reset_available: true,
    });
    model.set_command_management_rows(vec![command]);
    model.apply(UiCommand::ShowActions);
    let view = model.frame().unwrap();
    assert!(view.action_panel.is_some() && view.navigation.standard.is_some());
    let context = crate::create_launcher_context();
    let mut time = 0.0;
    let mut draw = |events| {
        time += 0.2;
        crate::build_launcher_frame(
            &context,
            egui::RawInput {
                focused: true,
                time: Some(time),
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 720.0),
                )),
                ..Default::default()
            },
            &view,
        )
    };
    fn position(frame: &crate::NativeUiFrame, needle: &str) -> Option<egui::Pos2> {
        fn text(shape: &egui::Shape, needle: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.text().contains(needle) => {
                    Some(text.pos + egui::vec2(3.0, 3.0))
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| text(shape, needle)),
                _ => None,
            }
        }
        frame.output.shapes.iter().find_map(|shape| {
            text(&shape.shape, needle).filter(|position| shape.clip_rect.contains(*position))
        })
    }
    let click = |pos| {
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
    };
    let mut frame = draw(vec![]);
    let heading = position(&frame, "Managed command").expect("real action-sheet command group");
    frame = draw(click(heading));
    let pointer = position(&frame, "Search actions").expect("real action filter") + egui::vec2(30.0, 64.0);
    let mut alias = position(&frame, "saved alias");
    for _ in 0..32 {
        if alias.is_some() {
            break;
        }
        frame = draw(vec![
            egui::Event::PointerMoved(pointer),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -120.0),
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        alias = position(&frame, "saved alias");
    }
    draw(click(alias.expect(
        "real alias editor is reachable by action-sheet scrolling",
    )));
    let key = crate::command_edit_key(&reference, false);
    let editor = egui::Id::new(("crikey-setting-draft", key.as_str())).with("editor");
    assert_eq!(context.memory(|memory| memory.focused()), Some(editor));
    let press = |key, modifiers| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };
    draw(vec![
        press(egui::Key::A, egui::Modifiers::COMMAND),
        egui::Event::Text("edited-alias".into()),
    ]);
    let submitted = draw(vec![press(egui::Key::Enter, egui::Modifiers::NONE)]);
    assert!(submitted.commands.iter().any(|command| matches!(command, UiCommand::EditCommandShortcut { edit: crate::CommandPreferenceEdit::SetAlias(Some(alias)), .. } if alias == "edited-alias")));
    assert!(!submitted.commands.iter().any(|command| matches!(
        command,
        UiCommand::ActivateSelectedAction
            | UiCommand::ActivateAction { .. }
            | UiCommand::ActivateActionless { .. }
            | UiCommand::StandardActivate { .. }
            | UiCommand::ExecuteDefault
            | UiCommand::InvokeCommand { .. }
    )));
}

#[test]
fn actual_standard_controls_use_applied_hints_and_long_action_labels_ellipsis() {
    use crate::appearance::{
        AppearanceCache, AppearancePreferences, InterfaceSize, ResultDensity, SystemTheme, ThemePreference,
    };
    use crate::navigation::{CompiledNavigation, NavigationStyle};
    let mut definition = (*descriptor(1)).clone();
    let label = "A deliberately very long guest action label which must remain readable through an ellipsis rather than running beyond the launcher window";
    let entry = &mut Arc::make_mut(&mut definition.definitions)[0];
    entry.item.actions = vec![crikey_core::Action {
        action_id: crikey_core::ActionId("long-action".into()),
        label: label.into(),
        description: String::new(),
        applicable_categories: vec![],
        icon_reference: None,
        execution_policy: ExecutionPolicy::Plugin,
    }];
    let ActionMenuEntry::Action(binding) = &mut entry.action_sections[0].entries[0] else {
        unreachable!()
    };
    binding.action = Some(crikey_core::ActionId("long-action".into()));
    let mut model = LauncherViewModel::new();
    model.activate();
    open(&mut model, "long-actions", Arc::new(definition));
    let context = create_launcher_context();
    let appearance = AppearanceCache::new(
        AppearancePreferences {
            theme: ThemePreference::Light,
            interface_size: InterfaceSize::Large,
            result_density: ResultDensity::Comfortable,
            ..Default::default()
        },
        SystemTheme::Unknown,
    )
    .unwrap();
    set_launcher_appearance(&context, appearance.resolved());
    let navigation = CompiledNavigation::compile(
        NavigationStyle::Default,
        r#"{"show-actions":["Alt+Q"],"activate":["F8"]}"#,
    )
    .unwrap();
    set_launcher_navigation(&context, Arc::new(navigation.clone()));
    let mut time = 0.0;
    let mut draw = |view: &ViewModel, events| {
        time += 0.6;
        build_launcher_frame(
            &context,
            egui::RawInput {
                focused: true,
                events,
                time: Some(time),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(480.0, 720.0),
                )),
                ..Default::default()
            },
            view,
        )
    };
    let view = model.frame().unwrap();
    draw(&view, vec![]);
    let controls = draw(&view, vec![]);
    let hints = controls
        .output
        .shapes
        .iter()
        .filter(|shape| {
            matches!(&shape.shape,
        egui::Shape::Text(text) if text.galley.text() == "Alt+Q")
        })
        .count();
    assert!(
        hints >= 2,
        "both the actual standard Actions button and footer use the applied chord"
    );
    model.apply(UiCommand::ShowActions);
    let view = model.frame().unwrap();
    draw(&view, vec![]);
    let opened = draw(&view, vec![]);
    let action = opened
        .output
        .shapes
        .iter()
        .find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == label => Some((shape, text)),
            _ => None,
        })
        .expect("the real guest action is rendered");
    assert!(
        action.1.galley.elided,
        "long action labels use actual ellipsis layout"
    );
    let text_bounds = egui::Rect::from_min_size(action.1.pos, action.1.galley.size());
    assert!(action.0.clip_rect.contains_rect(text_bounds));
    assert!(text_bounds.right() < 480.0);
    assert!(opened.output.shapes.iter().any(|shape| matches!(&shape.shape,
        egui::Shape::Text(text) if text.galley.text() == "F8")));
    let hovering = draw(&view, vec![egui::Event::PointerMoved(text_bounds.center())]);
    let tooltip = draw(&view, vec![]);
    let tooltip = if tooltip.output.shapes.iter().any(|shape| {
        matches!(&shape.shape,
        egui::Shape::Text(text) if text.galley.text() == label && !text.galley.elided)
    }) {
        tooltip
    } else {
        draw(&view, vec![])
    };
    assert!(
        tooltip.output.shapes.iter().any(|shape| matches!(&shape.shape,
        egui::Shape::Text(text) if text.galley.text() == label && !text.galley.elided)),
        "the real elided action exposes its full title after hover delay; popup={} repaint={:?}",
        context.memory(|memory| memory.any_popup_open()),
        hovering
            .output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|viewport| viewport.repaint_delay)
    );
    assert!(!tooltip.commands.iter().any(|command| matches!(
        command,
        UiCommand::ActivateSelectedAction
            | UiCommand::StandardActivate { .. }
            | UiCommand::ActivateAction { .. }
    )));
    let filtered = navigation.without_chords(&[
        crikey_platform::Accelerator::parse("Alt+Q").unwrap(),
        crikey_platform::Accelerator::parse("F8").unwrap(),
    ]);
    set_launcher_navigation(&context, Arc::new(filtered));
    let unavailable = draw(&view, vec![press(egui::Key::Enter)]);
    assert!(!unavailable
        .commands
        .iter()
        .any(|command| matches!(command, UiCommand::ActivateSelectedAction)));
    for shape in &unavailable.output.shapes {
        if let egui::Shape::Text(text) = &shape.shape {
            assert!(!matches!(
                text.galley.text(),
                "Alt+Q" | "F8" | "Enter" | "Ctrl+K" | "Meta+K"
            ));
        }
    }
}

fn paint_route(
    context: &egui::Context,
    frame: &ViewModel,
    time: f64,
    events: Vec<egui::Event>,
) -> NativeUiFrame {
    build_launcher_frame(
        context,
        egui::RawInput {
            time: Some(time),
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(720.0, 520.0),
            )),
            ..Default::default()
        },
        frame,
    )
}

fn visible_label(output: &egui::FullOutput, label: &str) -> Option<egui::Rect> {
    output.shapes.iter().find_map(|shape| {
        let egui::epaint::Shape::Text(text) = &shape.shape else {
            return None;
        };
        let rect = text.galley.rect.translate(text.pos.to_vec2());
        (text.galley.text() == label && shape.clip_rect.contains_rect(rect)).then_some(rect)
    })
}

fn route_click(position: egui::Pos2) -> Vec<egui::Event> {
    vec![
        egui::Event::PointerMoved(position),
        egui::Event::PointerButton {
            pos: position,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: position,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]
}

#[test]
fn collection_double_click_activates_exact_selected_or_unselected_target_once() {
    for (list, image, index) in [
        (false, 0, 0),
        (false, 0, 1),
        (false, 1, 0),
        (false, 1, 1),
        (false, 2, 0),
        (false, 2, 1),
        (true, 0, 0),
        (true, 0, 1),
    ] {
        let collection_descriptor = || {
            let mut value = (*descriptor(6)).clone();
            if image != 0 {
                let StandardView::Grid(grid) = &mut value.view else {
                    unreachable!()
                };
                let pixels = Arc::new(crikey_core::preview::PreviewImage {
                    width: 48,
                    height: 48,
                    rgba: [40, 140, 210, 255].repeat(48 * 48),
                });
                for presentation in Arc::make_mut(&mut grid.collection.items) {
                    presentation.image = Some(pixels.clone());
                }
            }
            if list {
                let StandardView::Grid(grid) = value.view else {
                    unreachable!()
                };
                value.view = StandardView::List(grid.collection);
            }
            Arc::new(value)
        };
        let mut model = LauncherViewModel::new();
        model.activate();
        let mut context = open(&mut model, "double-click", collection_descriptor());
        let renderer = create_launcher_context();
        let frame = model.frame().unwrap();
        let first = paint_route(&renderer, &frame, 0.0, vec![]);
        let label = visible_label(&first.output, &format!("Item {index}")).unwrap();
        let position = if image != 0 {
            // Identify the fixture's real upload, then resolve its painted
            // geometry through the same tessellator used by the native renderer.
            // Images need not be represented as top-level Shape::Mesh values.
            let texture = first
                .output
                .textures_delta
                .set
                .iter()
                .find(|(_, delta)| delta.image.size() == [48, 48])
                .map(|(id, _)| *id)
                .expect("fresh grid raster upload");
            let primitives = renderer.tessellate(first.output.shapes.clone(), first.output.pixels_per_point);
            let mut raster = None;
            for primitive in &primitives {
                let egui::epaint::Primitive::Mesh(mesh) = &primitive.primitive else {
                    continue;
                };
                if mesh.texture_id != texture {
                    continue;
                }
                // Tessellation may batch several image quads into one mesh.
                // Each unrounded raster triangle spans its own image bounds.
                for triangle in mesh.indices.chunks_exact(3) {
                    let rect = egui::Rect::from_points(&[
                        mesh.vertices[triangle[0] as usize].pos,
                        mesh.vertices[triangle[1] as usize].pos,
                        mesh.vertices[triangle[2] as usize].pos,
                    ]);
                    if rect.left() < label.center().x
                        && rect.right() > label.center().x
                        && rect.bottom() <= label.top()
                        && primitive.clip_rect.contains_rect(rect)
                        && raster.is_none_or(|previous: egui::Rect| rect.bottom() > previous.bottom())
                    {
                        raster = Some(rect);
                    }
                }
            }
            let center = raster.expect("visible grid raster for exact tile").center();
            if image == 2 {
                // Same tile, outside both the raster and label.
                center + egui::vec2(70.0, 0.0)
            } else {
                center
            }
        } else {
            label.center()
        };
        // Native window_event reports the physical press before egui recognizes release.
        assert!(model.apply(UiCommand::PointerActivity).is_none());
        let click = paint_route(&renderer, &frame, 0.1, route_click(position));
        assert!(apply_standard_frame_commands(&mut model, click.commands)
            .iter()
            .all(|effect| matches!(effect, UiEffect::RefreshStandard(ViewRefreshReason::Selection))));
        assert_eq!(model.standard_refresh_pending, index != 0);
        let pending = model.frame().unwrap_or(frame);
        // Redraw the actual pending surface before the second physical click.
        let waiting = paint_route(&renderer, &pending, 0.15, vec![]);
        assert!(visible_label(&waiting.output, &format!("Item {index}")).is_some());
        assert!(model.apply(UiCommand::PointerActivity).is_none());
        let double = paint_route(&renderer, &pending, 0.2, route_click(position));
        let double_commands = match double.commands.as_slice() {
            [UiCommand::ApplyInputBatch { commands, .. }] => commands.as_slice(),
            commands => commands,
        };
        assert_eq!(
            double_commands
                .iter()
                .filter(|command| matches!(command, UiCommand::StandardDoubleClick { .. }))
                .count(),
            1
        );
        assert!(!double_commands
            .iter()
            .any(|command| matches!(command, UiCommand::StandardSelect { .. })));
        let mut executions = Vec::new();
        for effect in apply_standard_frame_commands(&mut model, double.commands) {
            let UiEffect::ExecuteStandard {
                context: actual,
                executable,
                ..
            } = effect
            else {
                panic!("unexpected double-click effect");
            };
            executions.push((actual, executable.target));
        }
        if index != 0 {
            assert!(executions.is_empty(), "pending definitions cannot execute");
            let queued_bytes = model.standard_activation_bytes();
            assert!(queued_bytes >= executable_bytes(model.standard_deferred_activation.as_ref().unwrap()));
            assert!(model.take_standard_activation().is_none());
            context.revision = NonZeroU64::new(12).unwrap();
            assert!(model.adopt_standard_revision(
                &owner(),
                7,
                ViewReply {
                    context: context.clone(),
                    descriptor: collection_descriptor(),
                }
            ));
            // Revision adoption retains the existing compact receipt; it no
            // longer creates a second full-surface allocation.
            assert!(model.within_navigation_budget());
            assert!(model.take_standard_activation().is_none());
            context.revision = NonZeroU64::new(13).unwrap();
            assert!(model.publish_standard_view(
                owner(),
                7,
                ViewReply {
                    context: context.clone(),
                    descriptor: collection_descriptor(),
                }
            ));
            let Some(UiEffect::ExecuteStandard {
                context: actual,
                executable,
                ..
            }) = model.take_standard_activation()
            else {
                panic!("validated double-click did not execute");
            };
            executions.push((actual, executable.target));
        }
        assert_eq!(executions, vec![(context.clone(), target(index))]);
        assert!(model.take_standard_activation().is_none());
        assert_eq!(model.standard_host_state().selected, Some(target(index)));
        let mut stale = context;
        stale.revision = NonZeroU64::new(10).unwrap();
        assert!(model
            .apply(UiCommand::StandardDoubleClick {
                context: stale,
                executable: ExecutableKey {
                    target: target(2),
                    action: None
                },
            })
            .is_none());
        assert_eq!(model.standard_host_state().selected, Some(target(index)));
    }
}

#[test]
fn nonfatal_applied_diagnostics_keep_live_collection_input_and_never_clear_route_failure() {
    use crate::navigation::{CompiledNavigation, NavigationAction};
    let mut model = LauncherViewModel::new();
    model.activate();
    open(&mut model, "warning-grid", descriptor(6));
    model.set_interface_diagnostic(
        InterfaceDiagnosticSource::Preferences,
        Some("Invalid desired preference; last-good appearance retained".into()),
    );
    model.set_interface_diagnostic(
        InterfaceDiagnosticSource::Shortcuts,
        Some("One shortcut unavailable: actually-held OS grab".into()),
    );
    let navigation = CompiledNavigation::default();
    let held = navigation
        .bindings()
        .iter()
        .find(|binding| binding.action == NavigationAction::ShowActions)
        .unwrap()
        .chord;
    let context = create_launcher_context();
    set_launcher_navigation(&context, Arc::new(navigation.without_chords(&[held])));
    let mut time = 0.0;
    let mut draw = |view: &ViewModel, events| {
        time += 0.05;
        build_launcher_frame(
            &context,
            egui::RawInput {
                focused: true,
                events,
                time: Some(time),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 640.0),
                )),
                ..Default::default()
            },
            view,
        )
    };
    let key = |key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    let view = model.frame().unwrap();
    assert!(view.navigation.can_go_back);
    assert!(view.navigation.unavailable.is_none());
    assert_eq!(view.navigation.interface_diagnostics.iter().flatten().count(), 2);
    draw(&view, vec![]);
    draw(&view, vec![]);
    let typed = draw(&view, vec![egui::Event::Text("jk".into())]);
    assert!(apply_standard_frame_commands(&mut model, typed.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Query)));
    assert_eq!(model.query, "jk");
    let view = model.frame().unwrap();
    let edited = draw(
        &view,
        vec![key(egui::Key::ArrowLeft), egui::Event::Text("x".into())],
    );
    assert!(apply_standard_frame_commands(&mut model, edited.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Query)));
    assert_eq!(model.query, "jxk");
    let view = model.frame().unwrap();
    let navigated = draw(&view, vec![key(egui::Key::ArrowDown), key(egui::Key::ArrowRight)]);
    assert!(apply_standard_frame_commands(&mut model, navigated.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Selection)));
    assert_eq!(model.standard_selected_target(), Some(target(3)));
    let acknowledged = model.frame().unwrap();
    assert!(acknowledged
        .input_receipt
        .as_ref()
        .is_some_and(|receipt| receipt.accepted));
    let continued = draw(&acknowledged, vec![]);
    assert!(apply_standard_frame_commands(&mut model, continued.commands)
        .contains(&UiEffect::RefreshStandard(ViewRefreshReason::Selection)));
    assert_eq!(model.standard_selected_target(), Some(target(4)));
    assert_eq!(model.query, "jxk");
    let view = model.frame().unwrap();
    assert!(view.navigation.unavailable.is_none());
    assert_eq!(view.navigation.interface_diagnostics.iter().flatten().count(), 2);
    let modifiers = held.modifiers();
    let filtered = draw(
        &view,
        vec![egui::Event::Key {
            key: egui::Key::K,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                ctrl: modifiers.ctrl,
                alt: modifiers.alt,
                shift: modifiers.shift,
                mac_cmd: modifiers.meta,
                command: modifiers.ctrl || modifiers.meta,
            },
        }],
    );
    assert!(apply_standard_frame_commands(&mut model, filtered.commands).is_empty());
    assert!(model.action_panel.is_none());
    assert_eq!(model.query, "jxk");
    assert_eq!(model.standard_selected_target(), Some(target(4)));
    model.apply(UiCommand::OpenSettings);
    model.set_interface_diagnostic(
        InterfaceDiagnosticSource::Shortcuts,
        Some("A newer actual OS grab warning".into()),
    );
    model.set_interface_diagnostic(InterfaceDiagnosticSource::Preferences, None);
    model.apply(UiCommand::CloseSettings);
    assert!(model.interface_diagnostics()[0].is_none());
    assert_eq!(
        model.interface_diagnostics()[1].as_deref(),
        Some("A newer actual OS grab warning")
    );
    let Some(NavigationRoute::Standard {
        owner: plugin,
        producer,
        route,
        ..
    }) = model.take_page_reopen()
    else {
        panic!("restored collection");
    };
    let request = model
        .open_standard_route(plugin, producer, StructuredRouteOutcome::Replace(route))
        .unwrap();
    assert!(model.publish_standard_view(
        owner(),
        7,
        ViewReply {
            context: ViewExecutionContext {
                route: request.route,
                session: request.session,
                revision: NonZeroU64::new(11).unwrap()
            },
            descriptor: descriptor(6),
        }
    ));
    model.standard_unavailable();
    model.set_interface_diagnostic(InterfaceDiagnosticSource::Shortcuts, None);
    let unavailable = model.frame().unwrap();
    assert!(unavailable.navigation.can_go_back);
    assert!(unavailable.navigation.unavailable.is_some());
    assert!(unavailable
        .navigation
        .interface_diagnostics
        .iter()
        .all(Option::is_none));
    let previous_query = model.query.clone();
    let refused = draw(&unavailable, vec![egui::Event::Text("must-not-edit".into())]);
    assert!(apply_standard_frame_commands(&mut model, refused.commands).is_empty());
    assert_eq!(model.query, previous_query);
    assert!(model.standard_selected_target().is_none());
    assert!(model.navigation_unavailable.is_some());
}

#[test]
fn pending_collection_double_click_discards_changed_definitions_and_superseding_intent() {
    for case in 0..22 {
        let list = case >= 11;
        let change = case % 11;
        let collection_descriptor = |count| {
            let mut value = (*descriptor(count)).clone();
            if list {
                let StandardView::Grid(grid) = value.view else {
                    unreachable!()
                };
                value.view = StandardView::List(grid.collection);
            }
            Arc::new(value)
        };
        let mut model = LauncherViewModel::new();
        model.activate();
        let mut context = open(&mut model, "deferred", collection_descriptor(6));
        let renderer = create_launcher_context();
        let frame = model.frame().unwrap();
        let first = paint_route(&renderer, &frame, 0.0, vec![]);
        let position = visible_label(&first.output, "Item 1").unwrap().center();
        model.apply(UiCommand::PointerActivity);
        assert!(apply_standard_frame_commands(
            &mut model,
            paint_route(&renderer, &frame, 0.1, route_click(position)).commands,
        )
        .iter()
        .all(|effect| matches!(effect, UiEffect::RefreshStandard(ViewRefreshReason::Selection))));
        let pending = model.frame().unwrap();
        paint_route(&renderer, &pending, 0.15, vec![]);
        model.apply(UiCommand::PointerActivity);
        assert!(apply_standard_frame_commands(
            &mut model,
            paint_route(&renderer, &pending, 0.2, route_click(position)).commands,
        )
        .is_empty());
        assert!(model.standard_deferred_activation.is_some());
        let mut replacement = (*collection_descriptor(6)).clone();
        match change {
            0 => Arc::make_mut(&mut replacement.definitions)[1].item.target = "replacement".into(),
            1 => {
                let ActionMenuEntry::Action(binding) =
                    &mut Arc::make_mut(&mut replacement.definitions)[1].action_sections[0].entries[0]
                else {
                    unreachable!()
                };
                binding.schema = Some(text_schema());
            }
            2 => replacement = (*collection_descriptor(1)).clone(),
            3 => {
                model.apply(UiCommand::SetQuery("newer".into()));
            }
            4 => {
                model.apply(UiCommand::SelectNext);
            }
            5 => {
                model.apply(UiCommand::Back);
            }
            6 => model.dismiss(),
            7 => model.standard_unavailable(),
            8 => {
                model.apply(UiCommand::PointerActivity);
            }
            9 => {
                model.apply(UiCommand::UserActivity);
            }
            _ => {
                model.apply(UiCommand::OpenSettings);
            }
        }
        let retired_packet = UiCommand::StandardDoubleClick {
            context: context.clone(),
            executable: ExecutableKey {
                target: target(1),
                action: None,
            },
        };
        context.revision = NonZeroU64::new(12).unwrap();
        model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context,
                descriptor: Arc::new(replacement),
            },
        );
        assert!(
            model.take_standard_activation().is_none(),
            "changed source/intent must not replay: {change}"
        );
        assert!(model.standard_deferred_activation.is_none());
        assert!(model.standard_pointer_source.is_none());
        assert!(
            model.apply(retired_packet).is_none(),
            "superseded old-context packet cannot revive an execution: {change}"
        );
    }
}

fn assert_selected_surface_visible(output: &egui::FullOutput, label: &str, style: &egui::Style) {
    let label = visible_label(output, label).expect("selected label must be inside its viewport");
    let selected = output
        .shapes
        .iter()
        .find_map(|shape| {
            let egui::epaint::Shape::Rect(rect) = &shape.shape else {
                return None;
            };
            (rect.fill == style.visuals.selection.bg_fill && rect.rect.contains(label.center()))
                .then_some((rect.rect, shape.clip_rect))
        })
        .expect("selected row/tile background");
    let viewport = selected.1.shrink(style.visuals.clip_rect_margin);
    assert!(
        viewport.contains_rect(label),
        "selected label must fit the actual viewport, not its expanded paint clip"
    );
    let visible = viewport.intersect(selected.0);
    assert!(
        visible.width() > 0.0 && visible.height() > 0.0,
        "selected row/tile must have positive area inside its scroll viewport"
    );
}

fn settle_route(
    renderer: &egui::Context,
    model: &mut LauncherViewModel,
    frame: &ViewModel,
    time: &mut f64,
    events: Vec<egui::Event>,
) -> NativeUiFrame {
    let mut output = paint_route(renderer, frame, *time, events);
    for _ in 0..24 {
        for command in output.commands {
            if let UiCommand::SetLogicalScroll { .. } = command {
                model.apply(command);
            }
        }
        *time += 1.0 / 60.0;
        output = paint_route(renderer, frame, *time, vec![]);
    }
    for command in &output.commands {
        if let UiCommand::SetLogicalScroll { .. } = command {
            model.apply(command.clone());
        }
    }
    output
}

#[test]
fn long_standard_collections_follow_keyboard_after_coalesced_refresh_but_preserve_pointer_and_query_scroll() {
    for (grid, painted) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut view = (*descriptor(96)).clone();
        if !grid {
            let StandardView::Grid(original) = &view.view else {
                unreachable!()
            };
            view.view = StandardView::List(original.collection.clone());
        }
        let view = Arc::new(view);
        let mut model = LauncherViewModel::new();
        model.activate();
        let mut context = open(&mut model, "long-collection", view.clone());
        let renderer = create_launcher_context();
        let mut time = 0.0;
        let frame = model.frame().unwrap();
        if painted {
            settle_route(&renderer, &mut model, &frame, &mut time, vec![]);
        }
        let restoration = model.navigation_restore;
        for _ in 0..3 {
            model.apply(UiCommand::PageDown);
        }
        let selected = model.selected;
        assert!(selected >= 24);
        context.revision = NonZeroU64::new(12).unwrap();
        assert!(model.adopt_standard_revision(
            &owner(),
            7,
            ViewReply {
                context: context.clone(),
                descriptor: view.clone(),
            }
        ));
        context.revision = NonZeroU64::new(13).unwrap();
        assert!(model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context: context.clone(),
                descriptor: view.clone(),
            }
        ));
        let frame = model.frame().unwrap();
        assert!(!frame.navigation.preserve_scroll);
        assert_eq!(model.navigation_restore, restoration);
        assert_eq!(frame.navigation.restoration, 0);
        let output = settle_route(&renderer, &mut model, &frame, &mut time, vec![]);
        assert_selected_surface_visible(&output.output, &format!("Item {selected}"), &renderer.style());
        // A real wheel gesture leaves the selected item behind, without a new selection.
        let output = settle_route(
            &renderer,
            &mut model,
            &frame,
            &mut time,
            vec![
                egui::Event::PointerMoved(egui::pos2(320.0, 200.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, 900.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(visible_label(&output.output, &format!("Item {selected}")).is_none());
        let manual = model.navigation_scroll.clone();
        let anchor_label = format!("Item {}", manual.row + if grid { 3 } else { 1 });
        let manual_rect = visible_label(&output.output, &anchor_label).unwrap();
        model.apply(UiCommand::SetQuery("keep anchor".into()));
        context.revision = NonZeroU64::new(14).unwrap();
        assert!(model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context: context.clone(),
                descriptor: view.clone(),
            }
        ));
        let frame = model.frame().unwrap();
        assert!(frame.navigation.preserve_scroll);
        assert_eq!(frame.navigation.scroll, manual);
        let output = settle_route(&renderer, &mut model, &frame, &mut time, vec![]);
        assert!(visible_label(&output.output, &format!("Item {selected}")).is_none());
        assert_eq!(model.navigation_scroll.row, manual.row);
        assert!((model.navigation_scroll.offset - manual.offset).abs() < 0.01);
        let restored_rect = visible_label(&output.output, &anchor_label).unwrap();
        assert!(
            (restored_rect.top() - manual_rect.top()).abs() < 0.01,
            "query refresh must preserve actual painted row position"
        );
        // Back's captured scroll remains authoritative even over the selected row.
        let saved = model.navigation_restoration();
        open(&mut model, "cover", descriptor(1));
        model.apply(UiCommand::Back);
        let Some(NavigationRoute::Standard {
            owner: plugin,
            producer,
            route,
            ..
        }) = model.take_page_reopen()
        else {
            panic!("missing long collection");
        };
        let request = model
            .open_standard_route(plugin, producer, StructuredRouteOutcome::Replace(route))
            .unwrap();
        context.session = request.session;
        context.route = request.route;
        context.revision = NonZeroU64::new(15).unwrap();
        assert!(model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context,
                descriptor: view
            }
        ));
        let frame = model.frame().unwrap();
        assert!(frame.navigation.preserve_scroll);
        assert_eq!(frame.navigation.scroll, saved.scroll);
        let output = settle_route(&renderer, &mut model, &frame, &mut time, vec![]);
        assert!(visible_label(&output.output, &format!("Item {selected}")).is_none());
        assert_eq!(model.navigation_scroll.row, manual.row);
        assert!((model.navigation_scroll.offset - manual.offset).abs() < 0.01);
        let restored_rect = visible_label(&output.output, &anchor_label).unwrap();
        assert!(
            (restored_rect.top() - manual_rect.top()).abs() < 0.01,
            "Back must preserve actual painted row position"
        );
    }
}

fn settle_route_on_requested_repaints(
    renderer: &egui::Context,
    model: &mut LauncherViewModel,
    frame: &ViewModel,
    time: &mut f64,
) -> NativeUiFrame {
    for _ in 0..64 {
        let output = paint_route(renderer, frame, *time, vec![]);
        for command in &output.commands {
            if let UiCommand::SetLogicalScroll { .. } = command {
                model.apply(command.clone());
            }
        }
        let delay = output.output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        if delay > std::time::Duration::from_millis(50) {
            return output;
        }
        *time += delay
            .max(std::time::Duration::from_secs_f64(1.0 / 60.0))
            .as_secs_f64();
    }
    panic!("grid follow did not settle its requested repaints");
}

#[test]
fn image_grid_keyboard_follow_is_visible_on_next_paint_after_each_pending_refresh() {
    let mut view = (*descriptor(120)).clone();
    let StandardView::Grid(grid) = &mut view.view else {
        unreachable!()
    };
    grid.collection.initial_selection = Some(target(2));
    let image = Arc::new(crikey_core::preview::PreviewImage {
        width: 2,
        height: 2,
        rgba: [40, 140, 210, 255].repeat(4),
    });
    for presentation in Arc::make_mut(&mut grid.collection.items) {
        presentation.image = Some(image.clone());
    }
    let mut model = LauncherViewModel::new();
    model.activate();
    let mut context = open(&mut model, "native-paging", Arc::new(view.clone()));
    let renderer = create_launcher_context();
    let mut time = 0.0;
    let frame = model.frame().unwrap();
    settle_route_on_requested_repaints(&renderer, &mut model, &frame, &mut time);
    let restoration = model.navigation_restore;
    let mut current = frame;
    for _ in 0..3 {
        let previous = model.selected;
        assert!(matches!(
            model.apply(UiCommand::PageDown),
            Some(UiEffect::RefreshStandard(ViewRefreshReason::Selection))
        ));
        assert!(model.selected > previous);
        let pending = model.frame().unwrap();
        assert!(pending.navigation.standard_refresh_pending);
        let started = time;
        for elapsed in [0.0, 0.3, 0.6] {
            time = started + elapsed;
            // Native PageDown press is a host command; its release reaches egui.
            let events = if elapsed == 0.0 {
                vec![egui::Event::Key {
                    key: egui::Key::PageDown,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }]
            } else {
                vec![]
            };
            let output = paint_route(&renderer, &pending, time, events);
            assert!(visible_label(&output.output, &format!("Item {}", model.selected)).is_none());
        }
        context.revision = NonZeroU64::new(context.revision.get() + 1).unwrap();
        view.title = format!("Grid | selected item-{} | query (empty)", model.selected);
        assert!(model.publish_standard_view(
            owner(),
            7,
            ViewReply {
                context: context.clone(),
                descriptor: Arc::new(view.clone()),
            }
        ));
        current = model.frame().unwrap();
        assert!(!current.navigation.preserve_scroll);
        assert_eq!(model.navigation_restore, restoration);
        let published = paint_route(&renderer, &current, time, vec![]);
        assert_eq!(
            published.output.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            std::time::Duration::ZERO,
            "publishing keyboard selection must request its immediate follow paint"
        );
        time += 1.0 / 60.0;
        let output = paint_route(&renderer, &current, time, vec![]);
        assert_selected_surface_visible(
            &output.output,
            &format!("Item {}", current.selected),
            &renderer.style(),
        );
        let output = settle_route_on_requested_repaints(&renderer, &mut model, &current, &mut time);
        assert_selected_surface_visible(
            &output.output,
            &format!("Item {}", current.selected),
            &renderer.style(),
        );
    }
    let output = settle_route(
        &renderer,
        &mut model,
        &current,
        &mut time,
        vec![
            egui::Event::PointerMoved(egui::pos2(320.0, 200.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 900.0),
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert!(visible_label(&output.output, &format!("Item {}", current.selected)).is_none());
    let manual = model.navigation_scroll.clone();
    let output = settle_route_on_requested_repaints(&renderer, &mut model, &current, &mut time);
    assert_eq!(model.navigation_scroll, manual);
    assert!(visible_label(&output.output, &format!("Item {}", current.selected)).is_none());
}
