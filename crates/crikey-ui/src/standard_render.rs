//! Standard routes reuse native rows, prepared preview and raster ownership.
use super::*;
use crate::ActionTarget;
use crikey_core::structured_arguments::{ExecutableKey, OwnedItem};
use crikey_core::structured_view::{ActionMenuEntry, StandardView};

// egui's multi-click counter is global, not an executable identity. Retain one
// bounded first-click receipt, shared by list and raster tiles.
#[derive(Clone)]
struct PointerGesture {
    owner: crikey_core::PluginId,
    producer: u64,
    context: crikey_core::structured_view::ViewExecutionContext,
    definition: Arc<crikey_core::structured_view::RouteItemDefinition>,
    executable: ExecutableKey,
    view: Option<crate::ViewId>,
    query: Arc<str>,
    scope: Option<crate::ScopeIdentity>,
    rect: egui::Rect,
    time: f64,
}

fn gesture_id() -> egui::Id {
    egui::Id::new("crikey-standard-pointer-gesture")
}

pub(super) fn clear_pointer_gesture(context: &egui::Context) {
    context.data_mut(|data| data.remove::<PointerGesture>(gesture_id()));
}

pub(super) fn retire_pointer_gesture(context: &egui::Context, model: &ViewModel, inspect_input: bool) {
    let expired = context
        .data(|data| data.get_temp::<PointerGesture>(gesture_id()))
        .is_some_and(|gesture| {
            context.input(|input| input.time) - gesture.time >= 0.3
                || gesture.view != model.view
                || gesture.query.as_ref() != model.query
                || gesture.scope.as_ref().map(|scope| (&scope.owner, &scope.id))
                    != model
                        .navigation
                        .selected_scope
                        .as_ref()
                        .map(|scope| (&scope.owner, &scope.id))
                || model.settings_open
                || model.action_panel.is_some()
                || model.navigation.inline_arguments.is_some()
                || (inspect_input
                    && context.input(|input| {
                        let mut primary_presses = 0;
                        input.events.iter().any(|event| match event {
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed: true,
                                ..
                            } => {
                                primary_presses += 1;
                                primary_presses > 1 || !gesture.rect.contains(*pos)
                            }
                            egui::Event::Key { pressed: true, .. }
                            | egui::Event::Text(_)
                            | egui::Event::Paste(_)
                            | egui::Event::MouseWheel { .. } => true,
                            _ => false,
                        })
                    }))
                || model.navigation.standard.as_ref().is_none_or(|surface| {
                    gesture.owner != surface.owner
                        || gesture.producer != surface.producer
                        || gesture.context.session != surface.context.session
                        || gesture.context.route != surface.context.route
                })
        });
    if expired {
        clear_pointer_gesture(context);
    }
}

pub(super) fn pointer_click(
    ui: &egui::Ui,
    response: &egui::Response,
    model: &ViewModel,
    row: &ResultRow,
    commands: &mut Vec<UiCommand>,
) {
    if !response.clicked_by(egui::PointerButton::Primary) {
        return;
    }
    let Some(surface) = &model.navigation.standard else {
        return;
    };
    let ActionTarget::Result { owner, item } = &row.target else {
        return;
    };
    let executable = ExecutableKey {
        target: OwnedItem {
            owner: owner.clone(),
            item: item.clone(),
        },
        action: row.default_action.as_ref().map(|action| action.action_id.clone()),
    };
    let first = ui.data_mut(|data| {
        let first = data.get_temp::<PointerGesture>(gesture_id());
        data.remove::<PointerGesture>(gesture_id());
        first
    });
    let time = ui.input(|input| input.time);
    if let Some(first) = first.filter(|first| {
        time - first.time <= 0.3
            && first.view == model.view
            && first.query.as_ref() == model.query
            && first.scope.as_ref().map(|scope| (&scope.owner, &scope.id))
                == model
                    .navigation
                    .selected_scope
                    .as_ref()
                    .map(|scope| (&scope.owner, &scope.id))
            && first.rect == response.rect
            && first.executable == executable
            && first.owner == surface.owner
            && first.producer == surface.producer
            && first.context.session == surface.context.session
            && first.context.route == surface.context.route
            && surface
                .descriptor
                .definition(&executable.target)
                .is_some_and(|definition| {
                    crate::standard_view::unchanged_definition(&first.definition, definition, &executable)
                })
    }) {
        commands.push(UiCommand::StandardDoubleClick {
            context: if model.navigation.standard_refresh_pending {
                first.context.clone()
            } else {
                surface.context.clone()
            },
            executable,
        });
        return;
    }
    let Some(definition) = surface.descriptor.definition(&executable.target) else {
        return;
    };
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(300));
    ui.data_mut(|data| {
        data.insert_temp(
            gesture_id(),
            PointerGesture {
                owner: surface.owner.clone(),
                producer: surface.producer,
                context: surface.context.clone(),
                definition: Arc::new(definition.clone()),
                executable: executable.clone(),
                view: model.view,
                query: Arc::from(model.query.as_str()),
                scope: model.navigation.selected_scope.clone(),
                rect: response.rect,
                time,
            },
        )
    });
    if !model.navigation.standard_refresh_pending {
        commands.push(UiCommand::StandardSelect {
            context: surface.context.clone(),
            target: executable.target,
        });
    }
}

pub(super) fn primary_command(model: &ViewModel) -> Option<UiCommand> {
    let surface = model.navigation.standard.as_ref()?;
    if model.navigation.standard_refresh_pending {
        return None;
    }
    let executable = if let StandardView::Form(form) = &surface.descriptor.view {
        form.submit.clone()
    } else if let Some(row) = model.rows.get(model.selected) {
        let ActionTarget::Result { owner, item } = &row.target else {
            return None;
        };
        ExecutableKey {
            target: OwnedItem {
                owner: owner.clone(),
                item: item.clone(),
            },
            action: row.default_action.as_ref().map(|action| action.action_id.clone()),
        }
    } else {
        match &surface.descriptor.view {
            StandardView::Detail(detail) => {
                let target = detail.target.clone()?;
                let definition = surface.descriptor.definition(&target)?;
                ExecutableKey {
                    target,
                    action: definition.primary_action.clone(),
                }
            }
            _ => return None,
        }
    };
    Some(UiCommand::StandardActivate {
        context: surface.context.clone(),
        executable,
    })
}

pub(super) fn draw(
    ui: &mut egui::Ui,
    model: &ViewModel,
    commands: &mut Vec<UiCommand>,
    colors: &theme::Palette,
) {
    let Some(surface) = &model.navigation.standard else {
        if model.navigation.standard_route && model.navigation.unavailable.is_none() {
            ui.label("Loading view…");
        }
        return;
    };
    let pending = model.navigation.standard_refresh_pending;
    if pending && model.navigation.standard_pointer_source.is_none() {
        ui.label("Refreshing view…");
        return;
    }
    if matches!(
        surface.descriptor.view,
        StandardView::List(_) | StandardView::Grid(_)
    ) {
        let host = ui.ctx().data(|data| {
            data.get_temp::<bool>(query_edit_id().with("collection-navigation"))
                .unwrap_or(true)
        });
        ui.small(if host {
            "Collection navigation · type to search"
        } else {
            "Editing query · selection navigation returns to collection"
        });
    }
    if matches!(
        surface.descriptor.view,
        StandardView::Grid(_) | StandardView::Detail(_)
    ) {
        if let Some(status) = model
            .rows
            .get(model.selected)
            .and_then(|row| row.status.as_deref())
        {
            ui.add(egui::Label::new(egui::RichText::new(status).color(colors.warning)).truncate())
                .on_hover_text(status);
        }
    }
    let body_height = (ui.available_height()
        - colors.metrics.footer_height
        - (colors.metrics.item_spacing_y + colors.metrics.space_3) * 3.0
        - colors.metrics.control_height
        - if model.action_panel.is_some() {
            colors.metrics.scaled(actions_overlay_height())
                + (colors.metrics.item_spacing_y + colors.metrics.space_3)
        } else {
            0.0
        })
    .max(0.0);
    match &surface.descriptor.view {
        StandardView::List(_) => draw_results(ui, model, commands, colors, Some(body_height)),
        StandardView::Grid(grid) => {
            let scope = model.navigation.selected_scope.as_ref().map(|scope| &scope.id);
            let visible = |p: &&crikey_core::result_presentation::ItemPresentation| {
                scope.is_none_or(|scope| p.scopes.contains(scope))
            };
            let mut presentations = grid.collection.items.iter().filter(visible);
            let mut section_starts =
                crate::standard_view::grid_section_starts(&grid.collection, scope).peekable();
            let textures = preview_images(
                ui.ctx(),
                grid.collection
                    .items
                    .iter()
                    .filter(visible)
                    .filter_map(|p| p.image.as_ref()),
            );
            let columns = grid.columns as usize;
            let restore_id = ui.id().with((
                "standard-grid-restore",
                surface.context.session.logical_view.get(),
            ));
            let restoring = model.navigation.restoration != 0
                && ui.data(|data| data.get_temp::<u64>(restore_id)) != Some(model.navigation.restoration);
            ui.data_mut(|data| data.insert_temp(restore_id, model.navigation.restoration));
            let selection_id = ui.id().with("standard-grid-selection");
            let selection = (
                surface.context.session.surface.get(),
                surface.context.revision.get(),
                model.selected,
            );
            let follow = ui.data(|data| data.get_temp::<(u64, u64, usize)>(selection_id)) != Some(selection);
            ui.data_mut(|data| data.insert_temp(selection_id, selection));
            let keyboard_follow = follow
                && !restoring
                && !model.navigation.preserve_scroll
                && model.selected < model.rows.len();
            let mut first_visible = None;
            let restoration_spacing = ui.spacing().item_spacing.y;
            egui::ScrollArea::vertical()
                .id_salt("standard-grid")
                .max_height(body_height)
                // A fresh host keyboard choice must be visible on the next paint,
                // rather than spending another animation after the worker refresh.
                .animated(!keyboard_follow)
                .show_viewport(ui, |ui, viewport| {
                    let scroll_viewport = egui::Rect::from_min_size(
                        ui.max_rect().min + viewport.min.to_vec2(),
                        viewport.size(),
                    )
                    .intersect(ui.clip_rect());
                    let width = ((ui.available_width()
                        - ui.spacing().item_spacing.x * columns.saturating_sub(1) as f32)
                        / columns as f32)
                        .max(1.0);
                    let mut start = 0;
                    while start < model.rows.len() {
                        while section_starts.peek().is_some_and(|boundary| *boundary <= start) {
                            section_starts.next();
                        }
                        let section_end = section_starts.peek().copied().unwrap_or(model.rows.len());
                        let end = (start + columns).min(section_end);
                        let chunk = &model.rows[start..end];
                        if let Some(header) = model
                            .navigation
                            .section_headers
                            .iter()
                            .find(|header| header.row == start)
                        {
                            ui.strong(&header.label);
                        }
                        ui.horizontal(|ui| {
                            for (offset, row) in chunk.iter().enumerate() {
                                let index = start + offset;
                                let presentation = presentations.next();
                                let background = ui.painter().add(egui::Shape::Noop);
                                let tile = ui.allocate_ui_with_layout(
                                    egui::vec2(
                                        width,
                                        colors.metrics.row_height + colors.metrics.scaled(88.0),
                                    ),
                                    egui::Layout::top_down(egui::Align::Center),
                                    |ui| {
                                        if let Some(image) = presentation.and_then(|p| p.image.as_ref()) {
                                            if let Some(texture) =
                                                textures.get(&(Arc::as_ptr(image) as usize))
                                            {
                                                ui.add(
                                                    egui::Image::new((
                                                        *texture,
                                                        egui::vec2(image.width as f32, image.height as f32),
                                                    ))
                                                    .max_size(egui::vec2(width, colors.metrics.scaled(96.0))),
                                                );
                                            }
                                        }
                                        ui.add(egui::Label::new(&row.label).selectable(false));
                                        ui.small(&row.description);
                                    },
                                );
                                // One stable owner covers image, label and tile whitespace.
                                let response = ui.interact(
                                    tile.response.rect,
                                    ui.id().with(("standard-grid-tile", index)),
                                    egui::Sense::click(),
                                );
                                if index == model.selected {
                                    ui.painter().set(
                                        background,
                                        egui::Shape::rect_filled(
                                            response.rect,
                                            ui.visuals().widgets.inactive.rounding,
                                            colors.accent_soft,
                                        ),
                                    );
                                }
                                record_collection_focus(ui.ctx(), model, &response);
                                let visible_rect = tile.response.rect.intersect(scroll_viewport);
                                if first_visible.is_none()
                                    && visible_rect.width() > 0.0
                                    && visible_rect.height() > 0.0
                                {
                                    first_visible = Some(crate::LogicalScroll {
                                        row: index,
                                        offset: (scroll_viewport.top() - tile.response.rect.top()).max(0.0),
                                    });
                                }
                                if restoring
                                    && index
                                        == model
                                            .navigation
                                            .scroll
                                            .row
                                            .min(model.rows.len().saturating_sub(1))
                                {
                                    ui.scroll_to_rect(
                                        tile.response.rect.translate(egui::vec2(
                                            0.0,
                                            model.navigation.scroll.offset + restoration_spacing,
                                        )),
                                        Some(egui::Align::Min),
                                    );
                                }
                                pointer_click(ui, &response, model, row, commands);
                                if index == model.selected && keyboard_follow {
                                    response.scroll_to_me(None);
                                }
                            }
                        });
                        start = end;
                    }
                });
            if !restoring {
                if let Some(scroll) = first_visible {
                    if let Some(view) = model.view {
                        commands.push(UiCommand::SetLogicalScroll { view, scroll });
                    }
                }
            }
        }
        StandardView::Detail(detail) => {
            preview_render::draw_standard_detail(ui, surface, detail, commands, body_height, &colors.metrics)
        }
        StandardView::Form(_) => {}
    }
    if pending {
        return;
    }
    let selected = model
        .rows
        .get(model.selected)
        .and_then(|row| match &row.target {
            ActionTarget::Result { owner, item } => Some((owner, item)),
            _ => None,
        })
        .or_else(|| match &surface.descriptor.view {
            StandardView::Detail(detail) => {
                detail.target.as_ref().map(|target| (&target.owner, &target.item))
            }
            StandardView::Form(form) => Some((&form.submit.target.owner, &form.submit.target.item)),
            _ => None,
        });
    if let Some((owner, item)) = selected {
        if let Some(definition) = surface
            .descriptor
            .definitions
            .iter()
            .find(|definition| &definition.item.plugin_id == owner && &definition.item.stable_id == item)
        {
            ui.horizontal(|ui| {
                ui.menu_button("Actions", |ui| {
                    for section in &definition.action_sections {
                        ui.strong(&section.label);
                        menu(ui, surface, definition, &section.entries, commands);
                    }
                });
                draw_navigation_hint(ui, model, crate::navigation::NavigationAction::ShowActions);
            });
        }
    }
    if model.action_panel.is_some() {
        draw_actions(ui, model, commands, colors);
    }
}

fn menu(
    ui: &mut egui::Ui,
    surface: &crate::standard_view::StandardSurface,
    definition: &crikey_core::structured_view::RouteItemDefinition,
    entries: &[ActionMenuEntry],
    commands: &mut Vec<UiCommand>,
) {
    for entry in entries {
        match entry {
            ActionMenuEntry::Submenu { label, entries, .. } => {
                ui.menu_button(label, |ui| menu(ui, surface, definition, entries, commands));
            }
            ActionMenuEntry::Action(presentation) => {
                let label = presentation
                    .action
                    .as_ref()
                    .and_then(|id| definition.action(id))
                    .map_or("Run", |action| action.label.as_str());
                let label = if presentation.destructive {
                    egui::RichText::new(label).color(ui.visuals().error_fg_color)
                } else {
                    egui::RichText::new(label)
                };
                if ui.button(label).clicked() {
                    commands.push(UiCommand::StandardActivate {
                        context: surface.context.clone(),
                        executable: ExecutableKey {
                            target: OwnedItem {
                                owner: definition.item.plugin_id.clone(),
                                item: definition.item.stable_id.clone(),
                            },
                            action: presentation.action.clone(),
                        },
                    });
                    ui.close_menu();
                }
            }
        }
    }
}

// Uses the existing native page raster upload/cache, with no URL resolution.
fn preview_images<'a>(
    context: &egui::Context,
    images: impl Iterator<Item = &'a Arc<crikey_core::preview::PreviewImage>>,
) -> HashMap<usize, egui::TextureId> {
    use std::hash::{Hash, Hasher};
    let cache = context.data_mut(|data| {
        data.get_temp_mut_or_insert_with(page_textures_id(), || {
            Arc::new(Mutex::new(PageTextures::default()))
        })
        .clone()
    });
    let mut cache = lock_recover(&cache);
    let mut previous = std::mem::take(&mut cache.by_content);
    let mut result = HashMap::new();
    for image in images {
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        image.width.hash(&mut hash);
        image.height.hash(&mut hash);
        image.rgba.hash(&mut hash);
        let key = hash.finish();
        let texture = cache.by_content.entry(key).or_insert_with(|| {
            previous.remove(&key).unwrap_or_else(|| {
                context.load_texture(
                    "page-raster",
                    ColorImage::from_rgba_unmultiplied(
                        [image.width as usize, image.height as usize],
                        &image.rgba,
                    ),
                    TextureOptions::LINEAR,
                )
            })
        });
        result.insert(Arc::as_ptr(image) as usize, texture.id());
    }
    result
}
