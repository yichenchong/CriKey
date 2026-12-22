use super::*;
use crate::{LauncherViewModel, NavigationRestoration, PublicationIdentity, RootInputScope, UiCommand};
use crikey_core::structured_arguments::{
    ArgumentField, DropdownOption, ExecutableKey, FieldId, OptionId, OwnedItem, SubmissionFailureCode,
    SubmissionFieldCode, SubmissionFieldFailure, ValidationCode, MAX_TEXT_BYTES,
};
use crikey_core::{Generation, ItemId, PluginId};

fn password_schema() -> Arc<ArgumentSchema> {
    Arc::new(ArgumentSchema {
        fields: vec![ArgumentField {
            id: FieldId("password".into()),
            label: "Password".into(),
            required: true,
            placeholder: None,
            validation_message: Some("Use three to eight bytes".into()),
            kind: FieldKind::Password {
                min_bytes: 3,
                max_bytes: 8,
            },
        }],
    })
}
#[derive(Debug)]
struct FixedNavigationClock;
impl crate::NavigationClock for FixedNavigationClock {
    fn now(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
}

fn model(schema: Arc<ArgumentSchema>) -> LauncherViewModel {
    let mut model = LauncherViewModel::new();
    model.set_navigation_clock(Arc::new(FixedNavigationClock));
    model.activate();
    model.apply(UiCommand::SetQuery("typed command".into()));
    model.begin_generation(Generation::from_raw(1));
    model.open_inline_arguments(
        1,
        ExecutableKey {
            target: OwnedItem {
                owner: PluginId("typed.owner".into()),
                item: ItemId("item".into()),
            },
            action: None,
        },
        schema,
        PublicationIdentity::Catalog {
            instance: 1,
            generation: Generation::from_raw(1),
            producer: 1,
            publication: 1,
        },
        None,
    );
    model
}
fn paint(
    context: &egui::Context,
    editor: &mut TypedEditor,
    input: &InlineArguments,
    events: Vec<egui::Event>,
) -> (egui::FullOutput, Vec<UiCommand>, Option<TypedInputSubmission>) {
    let mut commands = Vec::new();
    let mut submission = None;
    let mut first = true;
    let mut raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(720.0, 520.0),
        )),
        focused: true,
        events,
        ..Default::default()
    };
    editor.prepare_input(context, &mut raw, Some(input), None);
    let output = context.run(raw, |context| {
        egui::CentralPanel::default().show(context, |ui| {
            if let Some(value) = editor.draw(ui, Some(input), &mut commands, first) {
                submission = Some(value);
            }
        });
        first = false;
    });
    (output, commands, submission)
}
fn text_position(output: &egui::FullOutput, needle: &str) -> egui::Pos2 {
    fn find(shape: &egui::Shape, needle: &str) -> Option<egui::Pos2> {
        match shape {
            egui::Shape::Text(text) if text.galley.text() == needle => {
                Some(text.pos + text.galley.size() * 0.5)
            }
            egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, needle)),
            _ => None,
        }
    }
    output
        .shapes
        .iter()
        .find_map(|shape| find(&shape.shape, needle))
        .expect("painted control")
}
fn contains_text(output: &egui::FullOutput, needle: &str) -> bool {
    fn contains(shape: &egui::Shape, needle: &str) -> bool {
        match shape {
            egui::Shape::Text(text) => text.galley.text().contains(needle),
            egui::Shape::Vec(shapes) => shapes.iter().any(|shape| contains(shape, needle)),
            _ => false,
        }
    }
    output.shapes.iter().any(|shape| contains(&shape.shape, needle))
}
fn click(position: egui::Pos2) -> Vec<egui::Event> {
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
fn ordered_native_input_cannot_cancel_a_replacement_typed_context() {
    for replacement in 0..4 {
        let mut model = model(password_schema());
        let original = model.frame().unwrap();
        let source = Arc::new(crate::ActionInputCheckpoint::of(&original));
        let mut input = model.inline_arguments().unwrap().clone();
        let context = crate::create_launcher_context();
        let mut editor = TypedEditor::default();
        paint(&context, &mut editor, &input, Vec::new());
        paint(
            &context,
            &mut editor,
            &input,
            vec![egui::Event::Text("hunter2".into())],
        );
        assert!(!editor.values.0.is_empty());
        match replacement {
            0 => input.revision += 1,
            1 => {
                let mut schema = (*input.schema).clone();
                schema.fields[0].label = "Replacement password".into();
                input.schema = Arc::new(schema);
            }
            2 => input.executable.target.item = ItemId("replacement".into()),
            _ => {
                input.source = PublicationIdentity::Catalog {
                    instance: 1,
                    generation: Generation::from_raw(1),
                    producer: 1,
                    publication: 2,
                }
            }
        }
        assert!(model.open_inline_arguments(
            input.revision,
            input.executable,
            input.schema,
            input.source,
            input.command,
        ));
        editor.retire_unless(model.inline_arguments());
        assert!(editor.values.0.is_empty(), "replacement retires live passwords");
        assert!(model
            .apply(UiCommand::ApplyInputBatch {
                continuation: Some(41),
                source,
                commands: vec![UiCommand::Cancel],
            })
            .is_none());
        assert!(model.inline_arguments().is_some());
        let current = model.frame().unwrap();
        assert!(!current.input_receipt.as_ref().unwrap().accepted);

        // The refusal retires only stale intent; a deliberate current batch
        // still follows the existing reducer/effect path.
        let effect = model.apply(UiCommand::ApplyInputBatch {
            continuation: Some(42),
            source: Arc::new(crate::ActionInputCheckpoint::of(&current)),
            commands: vec![UiCommand::Cancel],
        });
        let Some(crate::UiEffect::InputBatch { commands, .. }) = effect else {
            panic!("current typed input must be admitted");
        };
        for command in commands {
            model.apply(command);
        }
        model.finish_input_batch(42);
        assert!(model.inline_arguments().is_none());
    }
}

fn mixed_schema() -> Arc<ArgumentSchema> {
    let mut fields = password_schema().fields.clone();
    fields.insert(
        0,
        ArgumentField {
            id: FieldId("text".into()),
            label: "Text".into(),
            required: false,
            placeholder: Some("Public text".into()),
            validation_message: None,
            kind: FieldKind::Text {
                min_bytes: 0,
                max_bytes: 64,
                default: None,
                multiline: false,
            },
        },
    );
    Arc::new(ArgumentSchema { fields })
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

#[test]
fn native_text_select_all_paste_undo_and_redo_preserve_rendered_values_and_drafts() {
    for mixed in [false, true] {
        for command in [
            egui::Modifiers::CTRL | egui::Modifiers::COMMAND,
            egui::Modifiers::MAC_CMD | egui::Modifiers::COMMAND,
        ] {
            // Pinned egui's Shift+Command+Z branch is shadowed by its Undo
            // match even without typed routing. Cover supported Command+Y.
            let redo_key = egui::Key::Y;
            let mut schema = (*mixed_schema()).clone();
            if !mixed {
                schema
                    .fields
                    .retain(|field| matches!(field.kind, FieldKind::Text { .. }));
            }
            let FieldKind::Text { default, .. } = &mut schema.fields[0].kind else {
                unreachable!();
            };
            *default = Some("original".into());
            let mut model = model(Arc::new(schema));
            let context = crate::create_launcher_context();
            let mut editor = TypedEditor::default();
            let input = model.inline_arguments().unwrap().clone();
            let (output, _, _) = paint(&context, &mut editor, &input, Vec::new());
            assert!(contains_text(&output, "original"));
            for (stage, (events, expected)) in [
                (
                    vec![
                        key(egui::Key::A, command),
                        egui::Event::Paste("replacement".into()),
                    ],
                    "replacement",
                ),
                (vec![key(egui::Key::Z, command)], "original"),
                (vec![key(redo_key, command)], "replacement"),
            ]
            .into_iter()
            .enumerate()
            {
                let input = model.inline_arguments().unwrap().clone();
                let (output, commands, submission) = paint(&context, &mut editor, &input, events);
                assert!(submission.is_none());
                assert!(contains_text(&output, expected),
                    "mixed={mixed}, command={command:?}, redo={redo_key:?}, stage={stage}, expected={expected:?}, value={:?}, painted={:?}",
                    editor.values.0.get(&FieldId("text".into())),
                    output.shapes.iter().filter_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) => Some(text.galley.text()),
                        _ => None,
                    }).collect::<Vec<_>>(),
                );
                assert!(matches!(editor.values.0.get(&FieldId("text".into())),
                    Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) if text == expected));
                for command in commands {
                    model.apply(command);
                }
                assert_eq!(
                    model
                        .inline_arguments()
                        .unwrap()
                        .draft
                        .values
                        .get(&FieldId("text".into())),
                    Some(&NonSecretValue::Text(expected.into())),
                );
            }
        }
    }
}

#[test]
fn password_paste_before_pointer_transfer_stays_private_through_back_and_resume() {
    for cover in [false, true] {
        let mut model = model(mixed_schema());
        model.set_resume_delay(std::time::Duration::from_secs(60));
        let context = crate::create_launcher_context();
        let mut editor = TypedEditor::default();
        let input = model.inline_arguments().unwrap().clone();
        let (output, _, _) = paint(&context, &mut editor, &input, vec![]);
        paint(
            &context,
            &mut editor,
            &input,
            click(text_position(&output, "Enter password")),
        );
        let mut events = vec![egui::Event::Paste("canary".into())];
        events.extend(click(text_position(&output, "Public text")));
        events.push(egui::Event::Text("public".into()));
        let (output, commands, _) = paint(&context, &mut editor, &input, events);
        assert!(!contains_text(&output, "canary"));
        assert!(!format!("{commands:?}").contains("canary"));
        assert!(matches!(editor.values.0.get(&FieldId("password".into())),
            Some(StructuredValue::Password(password)) if password.expose_plaintext() == "canary"));
        assert!(matches!(editor.values.0.get(&FieldId("text".into())),
            Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) if text == "public"));
        for command in commands {
            model.apply(command);
        }
        let (_, commands, _) = paint(
            &context,
            &mut editor,
            model.inline_arguments().unwrap(),
            vec![egui::Event::Text("!".into())],
        );
        for command in commands {
            model.apply(command);
        }
        assert_eq!(
            model
                .inline_arguments()
                .unwrap()
                .draft
                .values
                .get(&FieldId("text".into())),
            Some(&NonSecretValue::Text("public!".into()))
        );
        assert_eq!(model.inline_arguments().unwrap().draft.values.len(), 1);
        if cover {
            model.open_settings(None);
            editor.retire_unless(model.inline_arguments());
            model.apply(UiCommand::Back);
        } else {
            model.dismiss();
            editor.retire_unless(model.inline_arguments());
            model.activate();
        }
        let restored = model.inline_arguments().expect("nonsecret draft restored");
        assert_eq!(
            restored.draft.values.get(&FieldId("text".into())),
            Some(&NonSecretValue::Text("public!".into()))
        );
        let (output, _, _) = paint(&context, &mut editor, restored, vec![]);
        assert!(!contains_text(&output, "canary"));
        assert!(matches!(editor.values.0.get(&FieldId("password".into())),
            Some(StructuredValue::Password(password)) if password.is_empty()));
    }
}

#[test]
fn pointer_and_tab_transfers_keep_both_sides_at_the_event_time_owner() {
    for reverse_fields in [false, true] {
        for keyboard in [false, true] {
            let mut schema = (*mixed_schema()).clone();
            if reverse_fields {
                schema.fields.reverse();
            }
            let model = model(Arc::new(schema));
            let input = model.inline_arguments().unwrap();
            let context = crate::create_launcher_context();
            context.options_mut(|options| options.max_passes = 1.try_into().unwrap());
            let mut editor = TypedEditor::default();
            let (output, _, _) = paint(&context, &mut editor, input, vec![]);
            paint(
                &context,
                &mut editor,
                input,
                click(text_position(&output, "Public text")),
            );
            let transfer = |to_password: bool, output: &egui::FullOutput| {
                if keyboard {
                    let backward = to_password == reverse_fields;
                    vec![key(
                        egui::Key::Tab,
                        if backward {
                            egui::Modifiers::SHIFT
                        } else {
                            egui::Modifiers::NONE
                        },
                    )]
                } else {
                    click(text_position(
                        output,
                        if to_password { "Enter password" } else { "public" },
                    ))
                }
            };
            let mut events = vec![egui::Event::Text("public".into())];
            events.extend(transfer(true, &output));
            events.push(egui::Event::Paste("secret".into()));
            let (output, commands, _) = paint(&context, &mut editor, input, events);
            assert!(!contains_text(&output, "secret"));
            assert!(!format!("{commands:?}").contains("secret"));
            assert!(matches!(editor.values.0.get(&FieldId("text".into())),
                Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) if text == "public"));
            assert!(matches!(editor.values.0.get(&FieldId("password".into())),
                Some(StructuredValue::Password(password)) if password.expose_plaintext() == "secret"));
            let password_id = egui::Id::new(("inline-password", input.revision, "password"));
            // Outside Context::run, read_response can resolve the previous
            // pass. These are the responses recorded by this actual paint.
            let password_rect = editor
                .fields
                .iter()
                .find_map(|(id, rect)| (*id == password_id).then_some(*rect))
                .expect("current rendered password control");
            assert!(password_rect.contains(text_position(&output, "••••••••")));
            let ime = output
                .platform_output
                .ime
                .as_ref()
                .expect("private owner publishes IME output");
            assert_eq!(context.memory(|memory| memory.focused()), Some(password_id));
            assert_eq!(ime.rect, password_rect);
            assert_eq!(ime.cursor_rect, password_rect);
            let mut events = vec![egui::Event::Text("!".into())];
            events.extend(transfer(false, &output));
            events.push(key(egui::Key::End, egui::Modifiers::NONE));
            events.push(egui::Event::Text("after".into()));
            let (output, commands, _) = paint(&context, &mut editor, input, events);
            assert!(!contains_text(&output, "secret"));
            assert!(!format!("{commands:?}").contains("secret"));
            assert!(matches!(editor.values.0.get(&FieldId("password".into())),
                Some(StructuredValue::Password(password)) if password.expose_plaintext() == "secret!"));
            assert!(matches!(editor.values.0.get(&FieldId("text".into())),
                Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) if text == "publicafter"));
            let text_id = egui::Id::new(("inline-text", input.revision, "text"));
            let text_rect = editor
                .fields
                .iter()
                .find_map(|(id, rect)| (*id == text_id).then_some(*rect))
                .expect("current rendered text control");
            assert!(text_rect.contains(text_position(&output, "publicafter")));
            let ime = output
                .platform_output
                .ime
                .as_ref()
                .expect("public owner publishes IME output");
            assert_eq!(context.memory(|memory| memory.focused()), Some(text_id));
            assert!(text_rect.contains_rect(ime.rect));
            assert!(text_rect.contains(ime.cursor_rect.center()));
        }
    }
}

#[test]
fn first_typed_paint_routes_tab_input_using_schema_field_order() {
    let model = model(mixed_schema());
    let input = model.inline_arguments().unwrap();
    let context = crate::create_launcher_context();
    let mut editor = TypedEditor::default();
    let (output, commands, _) = paint(
        &context,
        &mut editor,
        input,
        vec![
            egui::Event::Text("public".into()),
            key(egui::Key::Tab, egui::Modifiers::NONE),
            egui::Event::Paste("secret".into()),
        ],
    );
    assert!(!contains_text(&output, "secret"));
    assert!(!format!("{commands:?}").contains("secret"));
    assert!(matches!(editor.values.0.get(&FieldId("text".into())),
        Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) if text == "public"));
    assert!(matches!(editor.values.0.get(&FieldId("password".into())),
        Some(StructuredValue::Password(password)) if password.expose_plaintext() == "secret"));
}

#[test]
fn temporary_text_focus_does_not_publish_ime_for_dropdown_or_run_button() {
    for control in ["Choose…", "Run command"] {
        let mut schema = (*mixed_schema()).clone();
        schema
            .fields
            .retain(|field| matches!(field.kind, FieldKind::Text { .. }));
        schema.fields.push(ArgumentField {
            id: FieldId("choice".into()),
            label: "Choice".into(),
            required: false,
            placeholder: None,
            validation_message: None,
            kind: FieldKind::Dropdown {
                options: vec![DropdownOption {
                    id: OptionId("one".into()),
                    label: "One".into(),
                }],
                default: None,
            },
        });
        let mut model = model(Arc::new(schema));
        let input = model.inline_arguments().unwrap().clone();
        let context = crate::create_launcher_context();
        context.options_mut(|options| options.max_passes = 1.try_into().unwrap());
        let mut editor = TypedEditor::default();
        let (output, _, _) = paint(&context, &mut editor, &input, Vec::new());
        let mut events = vec![egui::Event::Text("public".into())];
        events.extend(click(text_position(&output, control)));
        let (output, commands, submission) = paint(&context, &mut editor, &input, events);
        assert!(contains_text(&output, "public"));
        assert!(output.platform_output.ime.is_none());
        if control == "Choose…" {
            assert!(context.memory(|memory| memory.any_popup_open()));
            assert!(submission.is_none());
        } else {
            assert!(!context.memory(|memory| memory.any_popup_open()));
            let submitted = submission.expect("real Run button submits the edited value");
            assert!(matches!(submitted.values.0.get(&FieldId("text".into())),
                Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) if text == "public"));
        }
        for command in commands {
            model.apply(command);
        }
        assert_eq!(
            model
                .inline_arguments()
                .unwrap()
                .draft
                .values
                .get(&FieldId("text".into())),
            Some(&NonSecretValue::Text("public".into())),
        );
    }
}

#[test]
fn typed_dropdown_escape_closes_only_popup_and_popup_click_does_not_edit_underneath() {
    let mut schema = (*mixed_schema()).clone();
    schema.fields.push(ArgumentField {
        id: FieldId("choice".into()),
        label: "Choice".into(),
        required: false,
        placeholder: None,
        validation_message: None,
        kind: FieldKind::Dropdown {
            options: vec![DropdownOption {
                id: OptionId("one".into()),
                label: "One".into(),
            }],
            default: None,
        },
    });
    let mut model = model(Arc::new(schema));
    let context = crate::create_launcher_context();
    let mut editor = TypedEditor::default();
    let input = model.inline_arguments().unwrap().clone();
    let (output, _, _) = paint(&context, &mut editor, &input, vec![]);
    paint(
        &context,
        &mut editor,
        &input,
        click(text_position(&output, "Enter password")),
    );
    let (output, commands, _) = paint(
        &context,
        &mut editor,
        &input,
        vec![egui::Event::Text("private".into())],
    );
    for command in commands {
        model.apply(command);
    }
    paint(
        &context,
        &mut editor,
        &input,
        click(text_position(&output, "Choose…")),
    );
    assert!(context.memory(|memory| memory.any_popup_open()));
    let (_, commands, _) = paint(
        &context,
        &mut editor,
        &input,
        vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
    );
    assert!(!context.memory(|memory| memory.any_popup_open()));
    assert!(!commands
        .iter()
        .any(|command| matches!(command, UiCommand::Cancel)));
    assert!(matches!(editor.values.0.get(&FieldId("password".into())),
        Some(StructuredValue::Password(password)) if password.expose_plaintext() == "private"));
    assert!(model.inline_arguments().is_some());

    let (output, _, _) = paint(&context, &mut editor, &input, vec![]);
    paint(
        &context,
        &mut editor,
        &input,
        click(text_position(&output, "Choose…")),
    );
    let mut events = click(text_position(&output, "Public text"));
    events.push(egui::Event::Text("popup".into()));
    let (output, commands, _) = paint(&context, &mut editor, &input, events);
    assert!(!contains_text(&output, "private"));
    assert!(!commands
        .iter()
        .any(|command| matches!(command, UiCommand::SetTypedDraft { .. })));
    assert!(matches!(editor.values.0.get(&FieldId("text".into())),
        Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) if text.is_empty()));
    let (_, commands, _) = paint(
        &context,
        &mut editor,
        &input,
        vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
    );
    assert!(commands
        .iter()
        .any(|command| matches!(command, UiCommand::Cancel)));
    for command in commands {
        model.apply(command);
    }
    editor.retire_unless(model.inline_arguments());
    assert!(model.inline_arguments().is_none());
    assert!(editor.values.0.is_empty());
}

#[test]
fn enter_fences_same_field_suffix_click_before_applying_prefix_text() {
    for (before, after, outside) in [
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (true, false, true),
    ] {
        let mut schema = (*mixed_schema()).clone();
        schema
            .fields
            .retain(|field| matches!(field.kind, FieldKind::Text { .. }));
        let model = model(Arc::new(schema));
        let input = model.inline_arguments().unwrap();
        let context = crate::create_launcher_context();
        context.options_mut(|options| options.max_passes = 1.try_into().unwrap());
        let mut editor = TypedEditor::default();
        paint(&context, &mut editor, input, vec![]);
        paint(
            &context,
            &mut editor,
            input,
            vec![
                egui::Event::Text("old".into()),
                key(egui::Key::End, egui::Modifiers::NONE),
            ],
        );
        let rect = editor.fields[0].1;
        let start = egui::pos2(rect.left() + 1.0, rect.center().y);
        let end = egui::pos2(rect.right() - 1.0, rect.center().y);
        let mut events = Vec::new();
        if before {
            events.extend(click(start));
        }
        events.extend([
            egui::Event::Text("x".into()),
            key(egui::Key::Enter, egui::Modifiers::NONE),
        ]);
        if after {
            events.extend(click(if before { end } else { start }));
        }
        if outside {
            events.push(egui::Event::PointerMoved(egui::pos2(710.0, 510.0)));
        }
        let (_, _, submission) = paint(&context, &mut editor, input, events);
        let submission = submission.expect("Enter submits only the genuine pointer/edit prefix");
        let expected = if before { "xold" } else { "oldx" };
        assert!(
            matches!(submission.values.0.get(&FieldId("text".into())),
            Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) if text == expected),
            "before={before}, after={after}, outside={outside}"
        );
    }
}

#[test]
fn keyboard_opened_dropdown_owns_same_batch_command_enter() {
    let mut schema = (*mixed_schema()).clone();
    schema
        .fields
        .retain(|field| matches!(field.kind, FieldKind::Text { .. }));
    schema.fields.push(ArgumentField {
        id: FieldId("choice".into()),
        label: "Choice".into(),
        required: true,
        placeholder: None,
        validation_message: None,
        kind: FieldKind::Dropdown {
            options: vec![DropdownOption {
                id: OptionId("one".into()),
                label: "One".into(),
            }],
            default: Some(OptionId("one".into())),
        },
    });
    let model = model(Arc::new(schema));
    let input = model.inline_arguments().unwrap();
    let context = crate::create_launcher_context();
    context.options_mut(|options| options.max_passes = 1.try_into().unwrap());
    let mut editor = TypedEditor::default();
    paint(&context, &mut editor, input, vec![]);
    paint(
        &context,
        &mut editor,
        input,
        vec![key(egui::Key::Tab, egui::Modifiers::NONE)],
    );
    assert_eq!(
        context.memory(|memory| memory.focused()),
        Some(editor.fields[1].0),
    );
    assert!(!context.memory(|memory| memory.any_popup_open()));
    assert!(input.schema.validate_values(&editor.values).is_ok());
    let (_, commands, submission) = paint(
        &context,
        &mut editor,
        input,
        vec![
            key(egui::Key::Enter, egui::Modifiers::NONE),
            key(egui::Key::Enter, egui::Modifiers::COMMAND),
        ],
    );
    assert!(
        submission.is_none(),
        "the first Enter transferred ownership to the popup"
    );
    assert!(context.memory(|memory| memory.any_popup_open()));
    assert!(!commands
        .iter()
        .any(|command| matches!(command, UiCommand::Cancel)));
}

#[test]
fn enter_submits_event_owner_prefix_before_partition_and_retires_all_later_edits() {
    for private_first in [false, true] {
        for keyboard in [false, true] {
            for ime in [false, true] {
                let mut schema = (*mixed_schema()).clone();
                if private_first {
                    schema.fields.reverse();
                }
                let mut model = model(Arc::new(schema));
                let input = model.inline_arguments().unwrap().clone();
                let context = crate::create_launcher_context();
                context.options_mut(|options| options.max_passes = 1.try_into().unwrap());
                let mut editor = TypedEditor::default();
                paint(&context, &mut editor, &input, vec![]);
                let mut events = vec![if private_first {
                    egui::Event::Paste("secret".into())
                } else {
                    egui::Event::Text("public".into())
                }];
                if keyboard {
                    events.push(key(egui::Key::Tab, egui::Modifiers::NONE));
                } else {
                    events.extend(click(editor.fields[1].1.center()));
                }
                let destination = if private_first { "public" } else { "secret" };
                if ime {
                    events.extend([
                        egui::Event::Ime(egui::ImeEvent::Enabled),
                        egui::Event::Ime(egui::ImeEvent::Preedit(destination.into())),
                        // Composition-owned Enter is not a submission boundary.
                        key(egui::Key::Enter, egui::Modifiers::NONE),
                        egui::Event::Ime(egui::ImeEvent::Commit(destination.into())),
                    ]);
                } else {
                    events.push(egui::Event::Paste(destination.into()));
                }
                events.push(key(egui::Key::Enter, egui::Modifiers::NONE));
                // Even a later owner transfer and private commit must be retired.
                events.extend(click(editor.fields[0].1.center()));
                events.push(egui::Event::Paste("tail".into()));
                events.push(egui::Event::Ime(egui::ImeEvent::Commit("tail".into())));
                events.push(key(egui::Key::Escape, egui::Modifiers::NONE));
                let (output, commands, submission) = paint(&context, &mut editor, &input, events);
                assert!(!contains_text(&output, "secret"));
                assert!(!contains_text(&output, "tail"));
                assert!(!format!("{commands:?}").contains("secret"));
                assert!(!commands
                    .iter()
                    .any(|command| matches!(command, UiCommand::Cancel)));
                for command in commands {
                    model.apply(command);
                }
                let submission = submission.expect("distinct Enter submits both owners' prefixes");
                assert!(model.accepts_typed_draft(
                    submission.revision,
                    submission.draft_revision,
                    submission.view,
                    submission.generation,
                ));
                assert!(matches!(submission.values.0.get(&FieldId("text".into())),
                    Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) if text == "public"));
                assert!(matches!(submission.values.0.get(&FieldId("password".into())),
                    Some(StructuredValue::Password(password)) if password.expose_plaintext() == "secret"));
                assert!(input.schema.validate_values(&submission.values).is_ok());
                assert_eq!(
                    model
                        .inline_arguments()
                        .unwrap()
                        .draft
                        .values
                        .get(&FieldId("text".into())),
                    Some(&NonSecretValue::Text("public".into())),
                );
                assert!(!model
                    .inline_arguments()
                    .unwrap()
                    .draft
                    .values
                    .contains_key(&FieldId("password".into())));
                assert!(!editor.values.0.contains_key(&FieldId("password".into())));
            }
        }
    }
}

#[test]
fn enter_follows_pointer_and_tab_transfers_to_multiline_and_dropdown_fields() {
    for dropdown in [false, true] {
        for pointer in [false, true] {
            let mut schema = (*password_schema()).clone();
            schema.fields[0].kind = FieldKind::Password {
                min_bytes: 1,
                max_bytes: 8,
            };
            schema.fields.push(ArgumentField {
                id: FieldId("next".into()),
                label: "Next".into(),
                required: false,
                placeholder: None,
                validation_message: None,
                kind: if dropdown {
                    FieldKind::Dropdown {
                        options: vec![DropdownOption {
                            id: OptionId("first".into()),
                            label: "First choice".into(),
                        }],
                        default: Some(OptionId("first".into())),
                    }
                } else {
                    FieldKind::Text {
                        min_bytes: 0,
                        max_bytes: 8,
                        default: None,
                        multiline: true,
                    }
                },
            });
            let mut model = model(Arc::new(schema));
            let input = model.inline_arguments().unwrap().clone();
            let context = crate::create_launcher_context();
            let mut editor = TypedEditor::default();
            paint(&context, &mut editor, &input, vec![]);
            paint(&context, &mut editor, &input, vec![egui::Event::Text("a".into())]);
            let mut events = if pointer {
                click(editor.fields[1].1.center())
            } else {
                vec![egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }]
            };
            events.push(egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
            let (_, commands, submission) = paint(&context, &mut editor, &input, events);
            assert!(submission.is_none(), "Enter belongs to the new field");
            for command in commands {
                model.apply(command);
            }
            assert!(model.inline_arguments().is_some());
            if dropdown {
                assert!(context.memory(|memory| memory.any_popup_open()));
                let (_, commands, submission) = paint(
                    &context,
                    &mut editor,
                    &input,
                    vec![egui::Event::Key {
                        key: egui::Key::Enter,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
                assert!(submission.is_none(), "open popup retains Enter ownership");
                for command in commands {
                    model.apply(command);
                }
                assert!(model.inline_arguments().is_some());
            } else {
                assert!(matches!(
                    editor.values.0.get(&FieldId("next".into())),
                    Some(StructuredValue::NonSecret(NonSecretValue::Text(value))) if value == "\n"
                ));
                assert!(matches!(
                    model.inline_arguments().unwrap().draft.values.get(&FieldId("next".into())),
                    Some(NonSecretValue::Text(value)) if value == "\n"
                ));
            }
            assert!(matches!(
                editor.values.0.get(&FieldId("password".into())),
                Some(StructuredValue::Password(value)) if value.expose_plaintext() == "a"
            ));
        }
    }
}

#[test]
fn native_password_input_is_fixed_masked_move_only_and_excluded_from_drafts() {
    let model = model(password_schema());
    let input = model.inline_arguments().unwrap();
    let context = crate::create_launcher_context();
    let mut editor = TypedEditor::default();
    paint(&context, &mut editor, input, Vec::new());
    let (_, commands, _) = paint(
        &context,
        &mut editor,
        input,
        vec![egui::Event::Text("hunter2".into())],
    );
    assert!(commands
        .iter()
        .any(|command| matches!(command, UiCommand::UserActivity)));
    assert!(!format!("{commands:?}").contains("hunter2"));
    assert!(commands
        .iter()
        .any(|command| matches!(command, UiCommand::SetTypedDraft { draft, .. } if draft.is_empty())));
    let (output, _, _) = paint(&context, &mut editor, input, Vec::new());
    text_position(&output, "••••••••");
    assert!(!contains_text(&output, "hunter2"));
    let position = text_position(&output, "Run command");
    let (_, _, submission) = paint(&context, &mut editor, input, click(position));
    let submission = submission.expect("valid native input submits");
    assert!(!format!("{submission:?}").contains("hunter2"));
    assert!(
        matches!(submission.values.0.get(&FieldId("password".into())), Some(StructuredValue::Password(password)) if password.expose_plaintext() == "hunter2")
    );
    assert!(
        editor.values.0.is_empty(),
        "a password must be re-entered after submission"
    );
    editor.retire_unless(None);
    assert!(editor.values.0.is_empty());
}

#[test]
fn native_password_edits_respect_schema_utf8_byte_bound_without_poisoning_submission() {
    let model = model(password_schema());
    let input = model.inline_arguments().unwrap();
    let context = crate::create_launcher_context();
    let mut editor = TypedEditor::default();
    paint(&context, &mut editor, input, Vec::new());
    paint(
        &context,
        &mut editor,
        input,
        vec![egui::Event::Text("ééé".into())],
    );
    let (_, commands, _) = paint(
        &context,
        &mut editor,
        input,
        vec![egui::Event::Paste("abc".into())],
    );
    assert!(!commands
        .iter()
        .any(|command| matches!(command, UiCommand::TypedInputActivity { .. })));
    let (output, _, _) = paint(
        &context,
        &mut editor,
        input,
        vec![egui::Event::Ime(egui::ImeEvent::Commit("é".into()))],
    );
    assert!(!contains_text(&output, "é"));
    let position = text_position(&output, "Run command");
    let (_, _, submission) = paint(&context, &mut editor, input, click(position));
    let submission = submission.expect("overflow refusal preserves a valid password");
    assert!(
        matches!(submission.values.0.get(&FieldId("password".into())), Some(StructuredValue::Password(password)) if password.expose_plaintext() == "éééé")
    );
    assert!(input.schema.validate_values(&submission.values).is_ok());
}

#[test]
fn password_focus_survives_earlier_field_validation_appearing_and_clearing() {
    let mut fields = password_schema().fields.clone();
    fields.insert(
        0,
        ArgumentField {
            id: FieldId("text".into()),
            label: "Text".into(),
            required: true,
            placeholder: None,
            validation_message: Some("Revise this text".into()),
            kind: FieldKind::Text {
                min_bytes: 1,
                max_bytes: 32,
                default: Some("ready".into()),
                multiline: false,
            },
        },
    );
    let mut model = model(Arc::new(ArgumentSchema { fields }));
    let context = crate::create_launcher_context();
    let mut editor = TypedEditor::default();
    let mut draw = |model: &mut LauncherViewModel, events| {
        let input = model.inline_arguments().unwrap().clone();
        let (output, commands, submission) = paint(&context, &mut editor, &input, events);
        for secret in ["alpha", "beta"] {
            assert!(!contains_text(&output, secret));
            assert!(!format!("{commands:?}").contains(secret));
        }
        for command in commands {
            model.apply(command);
        }
        (output, submission)
    };

    let (output, _) = draw(&mut model, vec![]);
    draw(&mut model, click(text_position(&output, "Enter password")));
    let (output, _) = draw(&mut model, vec![egui::Event::Text("alpha".into())]);
    let (_, submitted) = draw(&mut model, click(text_position(&output, "Run command")));
    let submitted = submitted.expect("the first valid form reaches submission");
    assert!(matches!(
        submitted.values.0.get(&FieldId("password".into())),
        Some(StructuredValue::Password(password)) if password.expose_plaintext() == "alpha"
    ));

    // Refocus the now-empty private editor while the first callback is pending.
    // Its receipt can still name an earlier field because no new edit occurred.
    let (output, _) = draw(&mut model, vec![]);
    draw(&mut model, click(text_position(&output, "Enter password")));
    model.inline_arguments_completed(
        submitted.revision,
        submitted.draft_revision,
        SubmissionOutcome::InvalidFields(vec![SubmissionFieldFailure {
            field: FieldId("text".into()),
            code: SubmissionFieldCode::Rejected,
        }]),
    );
    let (output, _) = draw(&mut model, vec![]);
    assert!(contains_text(&output, "Revise this text"));
    draw(&mut model, vec![egui::Event::Text("beta".into())]);
    assert!(model.inline_arguments().unwrap().outcome.is_none());
    // Editing retires the receipt and removes its label. Neither layout change
    // may redirect later raw text away from the focused private editor.
    draw(&mut model, vec![egui::Event::Text("!".into())]);
    let (output, _) = draw(&mut model, vec![]);
    assert!(!contains_text(&output, "Revise this text"));
    assert!(contains_text(&output, "••••••••"));
    let (_, submitted) = draw(&mut model, click(text_position(&output, "Run command")));
    let submitted = submitted.expect("the complete edited form reaches submission");
    assert!(model.accepts_typed_draft(
        submitted.revision,
        submitted.draft_revision,
        submitted.view,
        submitted.generation,
    ));
    assert!(matches!(
        submitted.values.0.get(&FieldId("password".into())),
        Some(StructuredValue::Password(password)) if password.expose_plaintext() == "beta!"
    ));
    assert!(matches!(
        submitted.values.0.get(&FieldId("text".into())),
        Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) if text == "ready"
    ));
    assert!(!model
        .inline_arguments()
        .unwrap()
        .draft
        .values
        .contains_key(&FieldId("password".into())));
}

#[test]
fn native_submit_enforces_required_bounds_and_dropdown_membership() {
    let schema = Arc::new(ArgumentSchema {
        fields: vec![
            ArgumentField {
                id: FieldId("text".into()),
                label: "Text".into(),
                required: true,
                placeholder: None,
                validation_message: None,
                kind: FieldKind::Text {
                    min_bytes: 3,
                    max_bytes: 8,
                    default: None,
                    multiline: false,
                },
            },
            ArgumentField {
                id: FieldId("choice".into()),
                label: "Choice".into(),
                required: true,
                placeholder: None,
                validation_message: None,
                kind: FieldKind::Dropdown {
                    options: vec![DropdownOption {
                        id: OptionId("one".into()),
                        label: "One".into(),
                    }],
                    default: None,
                },
            },
        ],
    });
    let model = model(schema);
    let input = model.inline_arguments().unwrap();
    let context = crate::create_launcher_context();
    let mut editor = TypedEditor::default();
    let (output, _, _) = paint(&context, &mut editor, input, Vec::new());
    let position = text_position(&output, "Run command");
    let (_, _, submission) = paint(&context, &mut editor, input, click(position));
    assert!(submission.is_none());
    assert!(editor
        .errors
        .iter()
        .any(|error| error.code == ValidationCode::Required));
    editor.values.0.insert(
        FieldId("text".into()),
        StructuredValue::NonSecret(NonSecretValue::Text("x".into())),
    );
    editor.values.0.insert(
        FieldId("choice".into()),
        StructuredValue::NonSecret(NonSecretValue::Dropdown(OptionId("absent".into()))),
    );
    let (output, _, _) = paint(&context, &mut editor, input, Vec::new());
    let position = text_position(&output, "Run command");
    let (_, _, submission) = paint(&context, &mut editor, input, click(position));
    assert!(submission.is_none());
    assert!(editor
        .errors
        .iter()
        .any(|error| error.code == ValidationCode::TooShort));
    assert!(editor
        .errors
        .iter()
        .any(|error| error.code == ValidationCode::InvalidSelection));
    editor.values.0.insert(
        FieldId("text".into()),
        StructuredValue::NonSecret(NonSecretValue::Text("123456789".into())),
    );
    let (output, _, _) = paint(&context, &mut editor, input, Vec::new());
    let position = text_position(&output, "Run command");
    let (_, _, submission) = paint(&context, &mut editor, input, click(position));
    assert!(submission.is_none());
    assert!(editor
        .errors
        .iter()
        .any(|error| error.code == ValidationCode::TooLong));
}

#[test]
fn p3_restores_only_shared_nonsecret_drafts_and_rejects_retired_submit_contexts() {
    let mut schema = (*password_schema()).clone();
    schema.fields.push(ArgumentField {
        id: FieldId("text".into()),
        label: "Text".into(),
        required: false,
        placeholder: None,
        validation_message: None,
        kind: FieldKind::Text {
            min_bytes: 0,
            max_bytes: 8,
            default: None,
            multiline: false,
        },
    });
    let mut model = model(Arc::new(schema));
    let original = model.inline_arguments().unwrap().clone();
    assert!(model.accepts_typed_input(original.revision, original.view, original.generation));
    model.apply(UiCommand::SetTypedDraft {
        revision: 1,
        draft_revision: 1,
        draft: [(
            FieldId("password".into()),
            NonSecretValue::Text("forbidden".into()),
        )]
        .into(),
    });
    assert!(model.inline_arguments().unwrap().draft.values.is_empty());
    model.apply(UiCommand::SetTypedDraft {
        revision: 1,
        draft_revision: 2,
        draft: [(FieldId("text".into()), NonSecretValue::Text("draft".into()))].into(),
    });
    let retained = model.inline_arguments().unwrap().draft.clone();
    model.open_settings(None);
    assert!(model.inline_arguments().is_none());
    model.close_settings();
    assert!(Arc::ptr_eq(&retained, &model.inline_arguments().unwrap().draft));
    assert!(!model.accepts_typed_input(original.revision, original.view, original.generation));
    model.begin_generation(Generation::from_raw(2));
    assert!(!model.accepts_typed_input(original.revision, original.view, original.generation));
    assert_eq!(model.inline_arguments().unwrap().draft.values.len(), 1);
    model.apply(UiCommand::Cancel);
    assert!(model.inline_arguments().is_none());
}

#[test]
fn scope_change_retires_old_work_and_unavailable_restoration_never_broadens() {
    let mut model = model(password_schema());
    let generation = Generation::from_raw(1);
    let scope = crate::ScopeIdentity {
        owner: PluginId("typed.owner".into()),
        id: crikey_core::result_presentation::ScopeId("private".into()),
        source: PublicationIdentity::Catalog {
            instance: 1,
            generation,
            producer: 1,
            publication: 1,
        },
    };
    model.set_root_presentation(
        generation,
        vec![crate::ScopeChoice {
            identity: scope.clone(),
            label: "Private".into(),
        }],
        Vec::new(),
        Vec::new(),
    );
    assert!(matches!(
        model.apply(UiCommand::SetScope(Some(scope.clone()))),
        Some(crate::UiEffect::Query(_))
    ));
    assert!(!model.admits_root_generation(generation));
    assert!(model.inline_arguments().is_none());
    model.restore_navigation_state(NavigationRestoration {
        query: "typed command".into(),
        scope: Some(scope.clone()),
        ..Default::default()
    });
    model.begin_generation(Generation::from_raw(2));
    model.set_root_presentation(Generation::from_raw(2), Vec::new(), Vec::new(), Vec::new());
    assert_eq!(model.selected_scope(), Some(&scope));
    let frame = model.frame().unwrap();
    assert_eq!(frame.navigation.selected_scope, Some(scope));
    assert!(frame.navigation.scopes.is_empty());
}

#[test]
fn mixed_p3_budget_charges_shared_drafts_once_and_native_editor_separately() {
    let schema = Arc::new(ArgumentSchema {
        fields: (0..64)
            .map(|index| ArgumentField {
                id: FieldId(format!("field-{index}")),
                label: "Text".into(),
                required: false,
                placeholder: None,
                validation_message: None,
                kind: FieldKind::Text {
                    min_bytes: 0,
                    max_bytes: MAX_TEXT_BYTES,
                    default: None,
                    multiline: false,
                },
            })
            .collect(),
    });
    let mut model = model(schema);
    model.apply(UiCommand::SetTypedDraft {
        revision: 1,
        draft_revision: 1,
        draft: (0..64)
            .map(|index| {
                (
                    FieldId(format!("field-{index}")),
                    NonSecretValue::Text("x".repeat(MAX_TEXT_BYTES)),
                )
            })
            .collect(),
    });
    let state = model.navigation_restoration();
    let shared: Vec<_> = (0..16)
        .map(|_| crate::navigation::Entry {
            route: crate::NavigationRoute::Root,
            rows: Arc::default(),
            descriptor: None,
            admitted_descriptor: None,
            gesture_descriptor: None,
            transient_bytes: 0,
            transient_pixels: 0,
            panel: None,
            render_standard: false,
            state: state.clone(),
        })
        .collect();
    assert!(crate::navigation::retained_bytes(shared.iter()) < crate::navigation::MAX_NAVIGATION_BYTES);
    let unique: Vec<_> = shared
        .into_iter()
        .map(|mut entry| {
            let input = entry.state.inline_arguments.as_mut().unwrap();
            input.draft = Arc::new((*input.draft).clone());
            entry
        })
        .collect();
    assert!(crate::navigation::retained_bytes(unique.iter()) > crate::navigation::MAX_NAVIGATION_BYTES);
}

#[test]
fn fixed_field_outcomes_cannot_publish_to_another_draft_or_name_unknown_fields() {
    let mut model = model(password_schema());
    model.inline_arguments_completed(
        99,
        0,
        SubmissionOutcome::InvalidFields(vec![SubmissionFieldFailure {
            field: FieldId("password".into()),
            code: SubmissionFieldCode::Rejected,
        }]),
    );
    assert!(model.inline_arguments().unwrap().outcome.is_none());
    model.inline_arguments_completed(
        1,
        0,
        SubmissionOutcome::InvalidFields(vec![SubmissionFieldFailure {
            field: FieldId("other".into()),
            code: SubmissionFieldCode::Rejected,
        }]),
    );
    assert!(model.inline_arguments().unwrap().outcome.is_none());
    model.inline_arguments_completed(
        1,
        0,
        SubmissionOutcome::InvalidFields(vec![SubmissionFieldFailure {
            field: FieldId("password".into()),
            code: SubmissionFieldCode::Rejected,
        }]),
    );
    let input = model.inline_arguments().unwrap();
    let (output, _, _) = paint(
        &crate::create_launcher_context(),
        &mut TypedEditor::default(),
        input,
        Vec::new(),
    );
    text_position(&output, "Use three to eight bytes");
    model.apply(UiCommand::Cancel);
    model.inline_arguments_completed(1, 0, SubmissionOutcome::Completed);
    assert!(model.inline_arguments().is_none());
}

#[test]
fn editing_or_resubmitting_retires_older_fixed_field_failures() {
    let mut model = model(password_schema());
    let identity = model.inline_arguments().unwrap().clone();
    model.apply(UiCommand::TypedInputActivity {
        revision: 1,
        draft_revision: 1,
    });
    model.apply(UiCommand::SetTypedDraft {
        revision: 1,
        draft_revision: 1,
        draft: Default::default(),
    });
    assert!(model.accepts_typed_draft(1, 1, identity.view, identity.generation));
    model.inline_arguments_completed(
        1,
        0,
        SubmissionOutcome::InvalidFields(vec![SubmissionFieldFailure {
            field: FieldId("password".into()),
            code: SubmissionFieldCode::Rejected,
        }]),
    );
    assert!(model.inline_arguments().unwrap().outcome.is_none());
    model.apply(UiCommand::TypedInputActivity {
        revision: 1,
        draft_revision: 2,
    });
    model.apply(UiCommand::SetTypedDraft {
        revision: 1,
        draft_revision: 2,
        draft: Default::default(),
    });
    assert!(!model.accepts_typed_draft(1, 1, identity.view, identity.generation));
    model.inline_arguments_completed(1, 1, SubmissionOutcome::Failed(SubmissionFailureCode::Failed));
    assert!(model.inline_arguments().unwrap().outcome.is_none());
    model.inline_arguments_completed(
        1,
        2,
        SubmissionOutcome::InvalidFields(vec![SubmissionFieldFailure {
            field: FieldId("password".into()),
            code: SubmissionFieldCode::Rejected,
        }]),
    );
    assert!(matches!(
        model.inline_arguments().unwrap().outcome,
        Some(SubmissionOutcome::InvalidFields(_))
    ));
}

#[test]
fn shortcut_root_uses_the_existing_p3_stack_and_restores_a_nonsecret_draft() {
    let mut schema = (*password_schema()).clone();
    schema.fields.push(ArgumentField {
        id: FieldId("text".into()),
        label: "Text".into(),
        required: false,
        placeholder: None,
        validation_message: None,
        kind: FieldKind::Text {
            min_bytes: 0,
            max_bytes: 8,
            default: None,
            multiline: false,
        },
    });
    let mut model = model(Arc::new(schema));
    model.apply(UiCommand::SetTypedDraft {
        revision: 1,
        draft_revision: 1,
        draft: [(FieldId("text".into()), NonSecretValue::Text("draft".into()))].into(),
    });
    let original = model.inline_arguments().unwrap().clone();
    assert!(model.open_root_input(RootInputScope::Clear));
    assert!(model.inline_arguments().is_none());
    assert!(model.selected_scope().is_none());
    model.apply(UiCommand::SetQuery("second command".into()));
    model.begin_generation(Generation::from_raw(2));
    model.apply(UiCommand::Back);
    assert!(Arc::ptr_eq(
        &original.draft,
        &model.inline_arguments().unwrap().draft
    ));
    assert_eq!(model.take_query_refresh().as_deref(), Some("typed command"));
    assert!(!model.accepts_typed_input(original.revision, original.view, original.generation));
}

#[test]
fn blank_scoped_roots_survive_shortcut_input_including_unavailable_scopes() {
    for (available, policy) in [
        (true, RootInputScope::Clear),
        (false, RootInputScope::Clear),
        (true, RootInputScope::PreserveIfRoot),
        (false, RootInputScope::PreserveIfRoot),
    ] {
        let mut model = LauncherViewModel::new();
        model.activate();
        let scope = crate::ScopeIdentity {
            owner: PluginId("typed.owner".into()),
            id: crikey_core::result_presentation::ScopeId("private".into()),
            source: PublicationIdentity::Catalog {
                instance: 1,
                generation: Generation::from_raw(1),
                producer: 1,
                publication: 1,
            },
        };
        model.restore_navigation_state(NavigationRestoration {
            scope: Some(scope.clone()),
            ..Default::default()
        });
        model.begin_generation(Generation::from_raw(1));
        model.set_root_presentation(
            Generation::from_raw(1),
            if available {
                vec![crate::ScopeChoice {
                    identity: scope.clone(),
                    label: "Private".into(),
                }]
            } else {
                Vec::new()
            },
            Vec::new(),
            Vec::new(),
        );
        assert!(model.open_root_input(policy));
        assert_eq!(
            model.selected_scope(),
            (policy == RootInputScope::PreserveIfRoot).then_some(&scope)
        );
        assert!(model.frame().unwrap().navigation.can_go_back);
        model.apply(UiCommand::Back);
        assert_eq!(model.selected_scope(), Some(&scope));
        assert!(model.navigation_restoration().query.is_empty());
        assert_eq!(model.take_query_refresh().as_deref(), Some(""));
    }
}

fn long_text_schema(bytes: usize) -> Arc<ArgumentSchema> {
    Arc::new(ArgumentSchema {
        fields: vec![ArgumentField {
            id: FieldId("text".into()),
            label: "Text".into(),
            required: true,
            placeholder: None,
            validation_message: None,
            kind: FieldKind::Text {
                min_bytes: 1,
                max_bytes: MAX_TEXT_BYTES,
                default: Some("a".repeat(bytes)),
                multiline: false,
            },
        }],
    })
}

#[test]
fn native_long_default_edits_stay_byte_bounded_and_submit_after_deletion() {
    let model = model(long_text_schema(5000));
    let input = model.inline_arguments().unwrap();
    let context = crate::create_launcher_context();
    let mut editor = TypedEditor::default();
    paint(&context, &mut editor, input, Vec::new());
    paint(&context, &mut editor, input, vec![egui::Event::Text("x".into())]);
    let Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) =
        editor.values.0.get(&FieldId("text".into()))
    else {
        panic!("native text value");
    };
    assert_eq!(text.len(), 5001);
    assert!(
        text.capacity() <= MAX_TEXT_BYTES,
        "ordinary growth must not poison later validation"
    );
    let (output, _, _) = paint(
        &context,
        &mut editor,
        input,
        vec![egui::Event::Key {
            key: egui::Key::Backspace,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    let Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) =
        editor.values.0.get(&FieldId("text".into()))
    else {
        panic!("native text value");
    };
    assert_eq!(text.len(), 5000);
    assert!(text.capacity() <= MAX_TEXT_BYTES);
    let position = text_position(&output, "Run command");
    let (_, _, submission) = paint(&context, &mut editor, input, click(position));
    let submission = submission.expect("valid edited default submits");
    assert!(input.schema.validate_values(&submission.values).is_ok());
}

#[test]
fn native_text_rejects_utf8_insertions_that_exceed_the_byte_bound() {
    let model = model(long_text_schema(MAX_TEXT_BYTES - 1));
    let input = model.inline_arguments().unwrap();
    let context = crate::create_launcher_context();
    let mut editor = TypedEditor::default();
    paint(&context, &mut editor, input, Vec::new());
    let (output, _, _) = paint(&context, &mut editor, input, vec![egui::Event::Text("é".into())]);
    let Some(StructuredValue::NonSecret(NonSecretValue::Text(text))) =
        editor.values.0.get(&FieldId("text".into()))
    else {
        panic!("native text value");
    };
    assert_eq!(text.len(), MAX_TEXT_BYTES - 1);
    assert!(text.capacity() <= MAX_TEXT_BYTES);
    let position = text_position(&output, "Run command");
    let (_, _, submission) = paint(&context, &mut editor, input, click(position));
    assert!(submission.is_some());
}

#[test]
fn back_source_refusal_retires_only_its_notice_when_current_typed_input_completes() {
    for unrelated_notice in [None, Some("Unrelated provider failure")] {
        let mut model = model(password_schema());
        let original = model.inline_arguments().unwrap().clone();
        assert!(model.open_root_input(RootInputScope::Clear));
        model.apply(UiCommand::SetQuery("another command".into()));
        model.begin_generation(Generation::from_raw(2));
        model.apply(UiCommand::Back);
        assert!(
            model.inline_arguments().is_some(),
            "Back restores the old logical nonsecret context"
        );
        assert_eq!(model.take_query_refresh().as_deref(), Some("typed command"));
        // The production source-admission gate refuses the restored old source.
        model.retire_unavailable_inline_arguments();
        assert!(model.inline_arguments().is_none());
        assert!(model
            .frame()
            .unwrap()
            .navigation
            .unavailable
            .as_deref()
            .is_some_and(|notice| notice.starts_with("Command input source changed")));
        if let Some(notice) = unrelated_notice {
            model.set_navigation_notice(notice.into());
        }
        model.begin_generation(Generation::from_raw(3));
        assert!(model.open_inline_arguments(
            2,
            original.executable,
            original.schema,
            PublicationIdentity::Catalog {
                instance: 1,
                generation: Generation::from_raw(3),
                producer: 2,
                publication: 2,
            },
            None,
        ));
        model.inline_arguments_completed(2, 0, SubmissionOutcome::Completed);
        assert_eq!(
            model.inline_arguments().unwrap().outcome,
            Some(SubmissionOutcome::Completed)
        );
        assert_eq!(
            model.frame().unwrap().navigation.unavailable.as_deref(),
            unrelated_notice
        );
    }
}
