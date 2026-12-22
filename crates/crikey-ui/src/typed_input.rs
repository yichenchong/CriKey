//! Root-only typed input. Live values never enter cloneable frames or commands.
use crikey_core::structured_arguments::{
    ArgumentSchema, ArgumentValues, FieldError, FieldKind, NonSecretValue, Password, StructuredValue,
    SubmissionOutcome,
};
use std::sync::Arc;
static NEXT_INPUT_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// UI editor identity only; descriptor authority remains the exact view context.
pub fn next_inline_input_revision() -> Option<u64> {
    NEXT_INPUT_REVISION
        .fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |revision| revision.checked_add(1),
        )
        .ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineArguments {
    pub revision: u64,
    pub draft_revision: u64,
    pub draft_retained: bool,
    pub schema: Arc<ArgumentSchema>,
    pub outcome: Option<SubmissionOutcome>,
    pub draft: Arc<crikey_core::structured_arguments::NonSecretDraft>,
    pub executable: crikey_core::structured_arguments::ExecutableKey,
    pub source: crate::PublicationIdentity,
    pub fingerprint: [u8; 32],
    pub view: crate::ViewId,
    pub generation: crikey_core::Generation,
    pub view_context: Option<crikey_core::structured_view::ViewExecutionContext>,
    pub command: Option<(crikey_core::CommandRef, u64)>,
}

/// Continuation authority, deliberately excluding all draft and live values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TypedInputIdentity {
    revision: u64,
    view: crate::ViewId,
    generation: crikey_core::Generation,
    fingerprint: [u8; 32],
    executable: crikey_core::structured_arguments::ExecutableKey,
    source: crate::PublicationIdentity,
    command: Option<(crikey_core::CommandRef, u64)>,
}

impl TypedInputIdentity {
    pub(crate) fn of(input: &InlineArguments) -> Self {
        Self {
            revision: input.revision,
            view: input.view,
            generation: input.generation,
            fingerprint: input.fingerprint,
            executable: input.executable.clone(),
            source: input.source.clone(),
            command: input.command.clone(),
        }
    }

    pub(crate) fn matches(&self, input: &InlineArguments) -> bool {
        self.revision == input.revision
            && self.view == input.view
            && self.generation == input.generation
            && self.fingerprint == input.fingerprint
            && self.executable == input.executable
            && self.source == input.source
            && self.command == input.command
    }
}

/// Move-only payload. Debug deliberately excludes even nonsecret argument text.
pub struct TypedInputSubmission {
    pub revision: u64,
    pub draft_revision: u64,
    pub view: crate::ViewId,
    pub generation: crikey_core::Generation,
    pub values: ArgumentValues,
}
impl std::fmt::Debug for TypedInputSubmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TypedInputSubmission")
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
pub(crate) struct TypedEditor {
    revision: Option<TypedInputIdentity>,
    draft_revision: u64,
    values: ArgumentValues,
    composing: bool,
    errors: Vec<FieldError>,
    // Last painted hit targets, bounded by the admitted schema's field count.
    // Input ownership is resolved before any TextEdit can take pointer focus.
    fields: Vec<(egui::Id, egui::Rect)>,
    prepared: Option<TypedInputBatch>,
}

#[derive(Debug, Default)]
struct TypedInputBatch {
    fresh: bool,
    ime_batch: bool,
    enter_submit: bool,
    cancel: bool,
    changed: bool,
    public_events: Vec<(egui::Id, crate::native::NativeEventStream)>,
    owner: Option<usize>,
    external_focus: Option<egui::Id>,
}

/// egui indexes characters; the schema and retained-value budget bound UTF-8 bytes.
pub(crate) struct BoundedTextBuffer<'a> {
    text: &'a mut String,
    max_bytes: usize,
    rejected: bool,
}

impl<'a> BoundedTextBuffer<'a> {
    pub(crate) fn new(text: &'a mut String, max_bytes: usize) -> Self {
        let mut buffer = Self {
            text,
            max_bytes,
            rejected: false,
        };
        buffer.compact();
        buffer
    }

    pub(crate) fn rejected(&self) -> bool {
        self.rejected
    }

    fn compact(&mut self) {
        if self.text.len() <= crikey_core::structured_arguments::MAX_TEXT_BYTES
            && self.text.capacity() > crikey_core::structured_arguments::MAX_TEXT_BYTES
        {
            *self.text = std::mem::take(self.text).into_boxed_str().into_string();
        }
    }

    fn byte_index(&self, character: usize) -> usize {
        self.text
            .char_indices()
            .nth(character)
            .map_or(self.text.len(), |(byte, _)| byte)
    }
}

impl egui::TextBuffer for BoundedTextBuffer<'_> {
    fn is_mutable(&self) -> bool {
        true
    }
    fn as_str(&self) -> &str {
        self.text
    }

    fn insert_text(&mut self, text: &str, character: usize) -> usize {
        let Some(bytes) = self
            .text
            .len()
            .checked_add(text.len())
            .filter(|bytes| *bytes <= self.max_bytes)
        else {
            self.rejected = true;
            return 0;
        };
        let at = self.byte_index(character);
        if bytes > self.text.capacity() {
            self.text.reserve_exact(bytes - self.text.len());
        }
        self.text.insert_str(at, text);
        text.chars().count()
    }

    fn delete_char_range(&mut self, characters: std::ops::Range<usize>) {
        let start = self.byte_index(characters.start);
        let end = self.byte_index(characters.end);
        if start <= end {
            self.text.replace_range(start..end, "");
        }
        self.compact();
    }
}

impl TypedEditor {
    /// Resolve ownership and cut submission tails before egui derives pointer,
    /// hit-test, focus and widget interaction state from the raw batch.
    pub(crate) fn prepare_input(
        &mut self,
        context: &egui::Context,
        raw: &mut egui::RawInput,
        input: Option<&InlineArguments>,
        outer_popup_target: Option<egui::Rect>,
    ) {
        let Some(input) = input else {
            self.clear();
            return;
        };
        let (focus, input_popup) = context.memory(|memory| (memory.focused(), memory.any_popup_open()));
        let fresh = self
            .revision
            .as_ref()
            .is_none_or(|identity| !identity.matches(input));
        if fresh {
            self.clear();
            self.revision = Some(TypedInputIdentity::of(input));
            self.draft_revision = input.draft_revision;
            self.values = input.schema.default_values().expect("admitted schema defaults");
            for (id, value) in &input.draft.values {
                self.values
                    .0
                    .insert(id.clone(), StructuredValue::NonSecret(value.clone()));
            }
        }
        let mut batch = TypedInputBatch {
            fresh,
            ime_batch: raw
                .events
                .iter()
                .any(|event| matches!(event, egui::Event::Ime(_))),
            owner: if input_popup {
                None
            } else if fresh {
                (!input.schema.fields.is_empty()).then_some(0)
            } else {
                self.fields.iter().position(|(id, _)| Some(*id) == focus)
            },
            external_focus: focus.filter(|id| !self.fields.iter().any(|(field, _)| field == id)),
            ..Default::default()
        };
        let mut popup_owned = input_popup;
        // This is the only event-time owner scan. Private edits are applied
        // directly, public edits move to their owner's stream, and all pointer
        // events in the admitted prefix remain in raw input for real egui.
        crate::native::route_native_input(context, &mut raw.events, |event, native_key| {
            let exact = native_key.as_ref().map(|key| key.modifiers);
            if batch.enter_submit {
                return false;
            }
            let (plain_key, command_key) = match event {
                egui::Event::Key { modifiers, .. } => (
                    exact.map_or(modifiers.is_none(), |modifiers| {
                        !modifiers.ctrl && !modifiers.alt && !modifiers.shift && !modifiers.meta
                    }),
                    exact.map_or(
                        modifiers.matches_logically(egui::Modifiers::COMMAND),
                        |modifiers| {
                            !modifiers.alt
                                && !modifiers.shift
                                && if cfg!(target_os = "macos") {
                                    modifiers.meta && !modifiers.ctrl
                                } else {
                                    modifiers.ctrl && !modifiers.meta
                                }
                        },
                    ),
                ),
                _ => (false, false),
            };
            match event {
                egui::Event::Key {
                    key: egui::Key::Tab,
                    pressed: true,
                    modifiers,
                    ..
                } if !popup_owned => {
                    if let Some(index) = batch.owner {
                        batch.owner = if modifiers.shift {
                            index.checked_sub(1)
                        } else {
                            index
                                .checked_add(1)
                                .filter(|index| *index < input.schema.fields.len())
                        };
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    ..
                } if !popup_owned => {
                    batch.owner = self.fields.iter().position(|(_, rect)| rect.contains(*pos));
                    popup_owned = outer_popup_target.is_some_and(|rect| rect.contains(*pos))
                        || batch.owner.is_some_and(|index| {
                            matches!(input.schema.fields[index].kind, FieldKind::Dropdown { .. })
                        });
                }
                egui::Event::Ime(egui::ImeEvent::Enabled) => self.composing = true,
                egui::Event::Ime(egui::ImeEvent::Preedit(text)) => {
                    self.composing = !text.is_empty();
                }
                egui::Event::Ime(egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled) => {
                    self.composing = false;
                }
                egui::Event::Key {
                    key: egui::Key::Enter | egui::Key::Space,
                    pressed: true,
                    ..
                } if !self.composing
                    && !popup_owned
                    && plain_key
                    && batch.owner.is_some_and(|index| {
                        matches!(input.schema.fields[index].kind, FieldKind::Dropdown { .. })
                    }) =>
                {
                    popup_owned = true;
                }
                egui::Event::Key {
                    key: egui::Key::Enter,
                    pressed: true,
                    ..
                } => {
                    if self.composing {
                        return false;
                    }
                    let singleline = batch.owner.is_some_and(|index| {
                        matches!(
                            input.schema.fields[index].kind,
                            FieldKind::Password { .. } | FieldKind::Text { multiline: false, .. }
                        )
                    });
                    if !popup_owned && (command_key || singleline && plain_key) {
                        batch.enter_submit = true;
                        return false;
                    }
                }
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed: true,
                    ..
                } if !popup_owned && !self.composing && !batch.ime_batch && plain_key => {
                    batch.cancel = true;
                    return false;
                }
                _ => {}
            }
            let edit = match event {
                egui::Event::Key {
                    key: egui::Key::Tab, ..
                } => false,
                egui::Event::Key { .. }
                | egui::Event::Text(_)
                | egui::Event::Paste(_)
                | egui::Event::Ime(_)
                | egui::Event::Copy
                | egui::Event::Cut => true,
                _ => false,
            };
            if !edit || popup_owned {
                return true;
            }
            let Some(field) = batch.owner.map(|index| &input.schema.fields[index]) else {
                return true;
            };
            match &field.kind {
                FieldKind::Text { .. } => {
                    let id = egui::Id::new(("inline-text", input.revision, &field.id.0));
                    let event = std::mem::replace(event, egui::Event::Copy);
                    if let Some((_, events)) = batch.public_events.iter_mut().find(|(owner, _)| *owner == id)
                    {
                        events.push(event, native_key);
                    } else {
                        let mut events = crate::native::NativeEventStream::default();
                        events.push(event, native_key);
                        batch.public_events.push((id, events));
                    }
                    false
                }
                FieldKind::Password { max_bytes, .. } => {
                    let entry = self.values.0.entry(field.id.clone()).or_insert_with(|| {
                        StructuredValue::Password(Password::new(String::new()).expect("empty password"))
                    });
                    let StructuredValue::Password(password) = entry else {
                        unreachable!("schema-owned password value");
                    };
                    match event {
                        egui::Event::Text(text)
                        | egui::Event::Paste(text)
                        | egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                            let end = password.expose_plaintext().len();
                            if text.len() <= max_bytes.saturating_sub(end) {
                                batch.changed |= password.replace_range(end..end, text).is_ok();
                            }
                            false
                        }
                        egui::Event::Key {
                            key: egui::Key::Backspace,
                            pressed: true,
                            ..
                        } => {
                            let text = password.expose_plaintext();
                            let end = text.len();
                            let start = text.char_indices().last().map_or(0, |(at, _)| at);
                            batch.changed |= password.replace_range(start..end, "").is_ok();
                            false
                        }
                        egui::Event::Ime(_) | egui::Event::Copy | egui::Event::Cut => false,
                        _ => true,
                    }
                }
                FieldKind::Dropdown { .. } => true,
            }
        });
        self.prepared = Some(batch);
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
    pub(crate) fn retire_unless(&mut self, input: Option<&InlineArguments>) {
        let matches = match (&self.revision, input) {
            (Some(identity), Some(input)) => identity.matches(input),
            (None, None) => true,
            _ => false,
        };
        if !matches {
            self.clear();
        }
    }
    pub(crate) fn draw(
        &mut self,
        ui: &mut egui::Ui,
        input: Option<&InlineArguments>,
        commands: &mut Vec<crate::UiCommand>,
        admit_input: bool,
    ) -> Option<TypedInputSubmission> {
        let Some(input) = input else {
            self.clear();
            return None;
        };
        let batch = if admit_input {
            self.prepared
                .take()
                .expect("typed input prepared before egui pass")
        } else {
            TypedInputBatch {
                owner: self
                    .fields
                    .iter()
                    .position(|(id, _)| ui.memory(|memory| memory.has_focus(*id))),
                ..Default::default()
            }
        };
        let TypedInputBatch {
            fresh,
            ime_batch,
            enter_submit,
            cancel,
            mut changed,
            mut public_events,
            owner: owner_index,
            external_focus,
        } = batch;
        self.fields.clear();
        ui.separator();
        for (index, field) in input.schema.fields.iter().enumerate() {
            ui.horizontal_wrapped(|ui| {
                ui.label(&field.label);
                if field.required {
                    ui.weak("*");
                }
            });
            match &field.kind {
                FieldKind::Text {
                    multiline, max_bytes, ..
                } => {
                    let entry =
                        self.values.0.entry(field.id.clone()).or_insert_with(|| {
                            StructuredValue::NonSecret(NonSecretValue::Text(String::new()))
                        });
                    if let StructuredValue::NonSecret(NonSecretValue::Text(text)) = entry {
                        let mut buffer = BoundedTextBuffer::new(text, *max_bytes);
                        let edit = if *multiline {
                            egui::TextEdit::multiline(&mut buffer)
                        } else {
                            egui::TextEdit::singleline(&mut buffer)
                        };
                        let id = egui::Id::new(("inline-text", input.revision, &field.id.0));
                        if fresh && index == 0 {
                            ui.memory_mut(|memory| memory.request_focus(id));
                        }
                        let events = public_events
                            .iter_mut()
                            .find(|(owner, _)| *owner == id)
                            .map(|(_, events)| std::mem::take(events))
                            .unwrap_or_default();
                        let has_events = !events.events.is_empty();
                        let previous_native = crate::native::swap_native_input(ui.ctx(), events.native);
                        let temporary_focus = has_events && owner_index != Some(index);
                        let previous_ime =
                            temporary_focus.then(|| ui.ctx().output_mut(|output| output.ime.take()));
                        if has_events || owner_index == Some(index) {
                            ui.memory_mut(|memory| {
                                // Raw Tab already set egui's traversal direction
                                // before this draw. Pre-register this real field
                                // without focus so traversal is settled before
                                // admitting its isolated event-time edit stream.
                                memory.stop_text_input();
                                memory.interested_in_focus(id);
                                memory.request_focus(id);
                            });
                        }
                        let (remaining, pointer) = ui.input_mut(|state| {
                            // Later owners must not move this prefix owner's
                            // temporary editing caret. Submission tails were
                            // already removed before egui derived interactions.
                            let pointer = (has_events && owner_index != Some(index))
                                .then(|| std::mem::take(&mut state.pointer));
                            (std::mem::replace(&mut state.events, events.events), pointer)
                        });
                        let response = ui.add(
                            edit.id(id)
                                .desired_width(ui.available_width())
                                .hint_text(field.placeholder.as_deref().unwrap_or("")),
                        );
                        ui.input_mut(|state| {
                            state.events = remaining;
                            if let Some(pointer) = pointer {
                                state.pointer = pointer;
                            }
                        });
                        crate::native::swap_native_input(ui.ctx(), previous_native);
                        if let Some(ime) = previous_ime {
                            // Prefix editing must not replace the destination
                            // field's OS composition anchor with this field's.
                            ui.ctx().output_mut(|output| output.ime = ime);
                        }
                        self.fields.push((id, response.rect));
                        changed |= response.changed();
                    }
                }
                FieldKind::Password { .. } => {
                    let entry = self.values.0.entry(field.id.clone()).or_insert_with(|| {
                        StructuredValue::Password(Password::new(String::new()).expect("empty password"))
                    });
                    if let StructuredValue::Password(password) = entry {
                        // A fixed mask is the only password text ever painted. Editing is
                        // append/backspace native text input, not a cloneable egui buffer.
                        let label = if password.is_empty() {
                            "Enter password"
                        } else {
                            password.masked()
                        };
                        // Validation labels can change preceding widget counts.
                        // Paint without focus, then give this editor one stable input owner.
                        let mask = ui.add(egui::Button::new(label).sense(egui::Sense::hover()));
                        let id = egui::Id::new(("inline-password", input.revision, &field.id.0));
                        let response = ui.interact(mask.rect, id, egui::Sense::click());
                        self.fields.push((id, response.rect));
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
                        });
                        if response.clicked() || fresh && index == 0 {
                            response.request_focus();
                        }
                        if response.has_focus() {
                            ui.painter().rect_stroke(
                                response.rect,
                                ui.visuals().widgets.inactive.rounding,
                                ui.visuals().selection.stroke,
                            );
                        }
                        if owner_index == Some(index) && !ui.memory(|memory| memory.any_popup_open()) {
                            // Keyboard transfer can establish this owner only
                            // after its widget interaction has already run.
                            ui.ctx().output_mut(|output| {
                                output.ime = Some(egui::output::IMEOutput {
                                    rect: response.rect,
                                    cursor_rect: response.rect,
                                });
                            });
                        }
                    }
                }
                FieldKind::Dropdown { options, .. } => {
                    let selected = match self.values.0.get(&field.id) {
                        Some(StructuredValue::NonSecret(NonSecretValue::Dropdown(id))) => Some(id.clone()),
                        _ => None,
                    };
                    let response = egui::ComboBox::from_id_salt((&field.id.0, input.revision))
                        .selected_text(
                            options
                                .iter()
                                .find(|option| Some(&option.id) == selected.as_ref())
                                .map_or("Choose…", |option| option.label.as_str()),
                        )
                        .show_ui(ui, |ui| {
                            for option in options {
                                if ui
                                    .selectable_label(Some(&option.id) == selected.as_ref(), &option.label)
                                    .clicked()
                                {
                                    self.values.0.insert(
                                        field.id.clone(),
                                        StructuredValue::NonSecret(NonSecretValue::Dropdown(
                                            option.id.clone(),
                                        )),
                                    );
                                    changed = true;
                                }
                            }
                        })
                        .response;
                    self.fields.push((response.id, response.rect));
                }
            }
            let invalid = self
                .errors
                .iter()
                .any(|error| error.field.as_ref() == Some(&field.id))
                || matches!(&input.outcome, Some(SubmissionOutcome::InvalidFields(errors)) if errors.iter().any(|error| error.field == field.id));
            if invalid {
                ui.label(field.validation_message.as_deref().unwrap_or("Check this field"));
            }
        }
        if ui.memory(|memory| memory.any_popup_open()) {
            // A prefix field may have borrowed focus while an outer popup was
            // drawn earlier in this pass. It must not retain an OS text-input
            // anchor or reclaim keyboard focus from that live popup.
            ui.ctx().output_mut(|output| output.ime = None);
            if admit_input {
                ui.memory_mut(|memory| {
                    if let Some(focused) = memory
                        .focused()
                        .filter(|id| self.fields.iter().any(|(field, _)| field == id))
                    {
                        memory.surrender_focus(focused);
                    }
                });
            }
        } else if admit_input {
            ui.memory_mut(|memory| {
                if let Some((owner, _)) = owner_index.and_then(|index| self.fields.get(index)) {
                    memory.request_focus(*owner);
                } else if let Some(focused) = external_focus {
                    memory.request_focus(focused);
                } else if let Some(focused) = memory
                    .focused()
                    .filter(|id| self.fields.iter().any(|(field, _)| field == id))
                {
                    memory.surrender_focus(focused);
                }
            });
        }
        if changed && admit_input {
            self.draft_revision = self.draft_revision.checked_add(1)?;
            self.errors.clear();
            commands.push(crate::UiCommand::TypedInputActivity {
                revision: input.revision,
                draft_revision: self.draft_revision,
            });
            commands.push(crate::UiCommand::UserActivity);
            if let Ok(draft) = input.schema.snapshot_values(&self.values) {
                commands.push(crate::UiCommand::SetTypedDraft {
                    revision: input.revision,
                    draft_revision: self.draft_revision,
                    draft,
                });
            }
        }
        if cancel {
            commands.push(crate::UiCommand::Cancel);
        }
        if let Some(SubmissionOutcome::Failed(_)) = input.outcome {
            ui.label("Submission refused; retry with the current command");
        }
        if matches!(input.outcome, Some(SubmissionOutcome::Completed)) {
            ui.label("Command completed");
        }
        if (ui.button("Run command").clicked() || enter_submit)
            && admit_input
            && !self.composing
            && (enter_submit || !ime_batch)
        {
            match input.schema.validate_values(&self.values) {
                Ok(()) => {
                    let draft = input.schema.snapshot_values(&self.values).unwrap_or_default();
                    self.draft_revision = self.draft_revision.checked_add(1)?;
                    commands.push(crate::UiCommand::TypedInputActivity {
                        revision: input.revision,
                        draft_revision: self.draft_revision,
                    });
                    commands.push(crate::UiCommand::SetTypedDraft {
                        revision: input.revision,
                        draft_revision: self.draft_revision,
                        draft: draft.clone(),
                    });
                    let values = std::mem::take(&mut self.values);
                    self.values.0 = draft
                        .into_iter()
                        .map(|(id, value)| (id, StructuredValue::NonSecret(value)))
                        .collect();
                    return Some(TypedInputSubmission {
                        revision: input.revision,
                        draft_revision: self.draft_revision,
                        view: input.view,
                        generation: input.generation,
                        values,
                    });
                }
                Err(errors) => self.errors = errors,
            }
        }
        None
    }
}

#[cfg(test)]
#[path = "typed_input_tests.rs"]
mod tests;
