use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    fmt,
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

use crikey_core::{NodeRole, NodeShape, PageColor, PageFrame, PageImage, PageInput, PageInputKind, PageNode};
use egui::{
    load::SizedTexture, text::LayoutJob, vec2, Align, Align2, ColorImage, FontFamily, FontId, Frame, Layout,
    Margin, RawInput, RichText, Rounding, Stroke, TextEdit, TextFormat, TextStyle, TextureHandle,
    TextureOptions, UiBuilder,
};
use egui_wgpu::{wgpu, Renderer, ScreenDescriptor};
use thiserror::Error;
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{ElementState, Ime, KeyEvent, MouseButton, MouseScrollDelta, Touch, TouchPhase, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    keyboard::{Key, KeyLocation, ModifiersState, NamedKey, NativeKey, NativeKeyCode, PhysicalKey},
    platform::scancode::PhysicalKeyExtScancode,
    window::{Window, WindowId, WindowLevel},
};

use crate::{
    theme, LauncherWindow, PageSurface, ResultRow, SettingControl, SettingRow, UiCommand, ViewModel,
    WebImeEvent, WebSurfaceFrame, WebSurfaceInput, WEB_MODIFIER_ALT, WEB_MODIFIER_CONTROL, WEB_MODIFIER_META,
    WEB_MODIFIER_SHIFT, WEB_POINTER_BUTTON_LEFT, WEB_POINTER_BUTTON_MIDDLE, WEB_POINTER_BUTTON_RIGHT,
};

/// Maximum number of activation-to-present observations retained in memory.
///
/// Retention is a fixed-size ring: observing another activation never grows a
/// collection and older samples are replaced in arrival order.
pub const ACTIVATION_SAMPLE_CAPACITY: usize = 128;

const SURFACE_RETRY_DELAY: Duration = Duration::from_millis(16);
const MAX_CONSECUTIVE_SURFACE_RETRIES: u32 = 60;

/// Configuration fixed before the native event loop starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeLauncherConfig {
    pub title: String,
    pub width: u32,
    pub height: u32,
    /// Whether the launcher's canvas is drawn see-through.
    ///
    /// A theme decision, and only that: it chooses whether the area *inside*
    /// the launcher's shape is filled with the canvas colour or left
    /// see-through. The shipped theme is opaque. Whether the window has a
    /// shape at all is [`Self::composited`].
    pub transparent: bool,
    /// Whether the desktop composites window transparency, as reported by the
    /// platform backend.
    ///
    /// The launcher's corners are rounded, which means presenting pixels that
    /// are not opaque. A desktop that composites shows the wallpaper through
    /// them; one that does not discards the alpha and presents solid black,
    /// turning each corner into a notch. The renderer squares the window off
    /// when this is false, so the fallback is the plain rectangle the launcher
    /// had before rather than four black corners.
    ///
    /// It is an input rather than something the renderer works out because the
    /// answer is session state — on X11, who owns `_NET_WM_CM_S0` — and
    /// reaching for the display server outside a platform backend is what this
    /// workspace does not do.
    pub composited: bool,
    /// How the surface paces presentation.
    ///
    /// [`wgpu::PresentMode::AutoVsync`] is the shipped default and the right
    /// one for the product: tearing is worse than a frame of latency. It is
    /// configurable only so a measurement harness can separate CriKey's own
    /// cost from the vblank wait, which is otherwise inside the same span —
    /// `get_current_texture` blocks on swapchain backpressure, and that happens
    /// inside the activation-to-present measurement.
    pub present_mode: wgpu::PresentMode,
}

impl Default for NativeLauncherConfig {
    fn default() -> Self {
        Self {
            title: "CriKey".to_owned(),
            width: theme::DEFAULT_WINDOW_WIDTH,
            height: theme::DEFAULT_WINDOW_HEIGHT,
            transparent: false,
            // The conservative default: a caller that has not asked its
            // platform backend gets the square window, because the failure
            // mode of guessing the other way is four black corners.
            composited: false,
            present_mode: wgpu::PresentMode::AutoVsync,
        }
    }
}

/// A failure to create, drive, or present the native renderer.
///
/// Window-system and graphics-driver failures cross the API as values. The
/// event loop exits cleanly after a terminal rendering failure rather than
/// panicking from an application callback.
#[derive(Debug, Error)]
pub enum RendererError {
    #[error("native event loop error: {0}")]
    EventLoop(#[from] winit::error::EventLoopError),
    #[error("native window creation failed: {0}")]
    Window(#[from] winit::error::OsError),
    #[error("GPU surface creation failed: {0}")]
    SurfaceCreation(#[from] wgpu::CreateSurfaceError),
    #[error("no graphics adapter can present to the launcher surface")]
    NoCompatibleAdapter,
    #[error("GPU device creation failed: {0}")]
    Device(#[from] wgpu::RequestDeviceError),
    #[error("the graphics adapter exposes no usable surface format")]
    NoSurfaceFormat,
    #[error("the graphics adapter exposes no usable surface alpha mode")]
    NoSurfaceAlphaMode,
    #[error("the launcher width and height must both be non-zero (received {width}x{height})")]
    InvalidWindowSize { width: u32, height: u32 },
    #[error("the native event loop is no longer accepting launcher requests")]
    EventLoopClosed,
    #[error("the GPU reported an uncaptured error: {0}")]
    Driver(String),
    #[error("the GPU surface ran out of memory")]
    SurfaceOutOfMemory,
    #[error("the native launcher window was destroyed while its event loop was running")]
    WindowDestroyed,
}

/// Allocation-bounded warm-activation latency measurements.
///
/// Requests received before the retained GPU surface is ready are cold-start
/// work and are excluded. `observe` records the first successful surface
/// presentation after each later activation. `snapshot` calculates nearest-rank
/// p95 over only the retained ring, while `total_samples` reports the
/// process-lifetime warm-sample count.
#[derive(Debug, Clone)]
pub struct ActivationLatencyTracker {
    samples: [Duration; ACTIVATION_SAMPLE_CAPACITY],
    len: usize,
    next: usize,
    total_samples: u64,
    latest: Option<Duration>,
}

impl Default for ActivationLatencyTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivationLatencyTracker {
    pub const fn new() -> Self {
        Self {
            samples: [Duration::ZERO; ACTIVATION_SAMPLE_CAPACITY],
            len: 0,
            next: 0,
            total_samples: 0,
            latest: None,
        }
    }

    pub fn observe(&mut self, elapsed: Duration) {
        self.samples[self.next] = elapsed;
        self.next = (self.next + 1) % ACTIVATION_SAMPLE_CAPACITY;
        self.len = self.len.saturating_add(1).min(ACTIVATION_SAMPLE_CAPACITY);
        self.total_samples = self.total_samples.saturating_add(1);
        self.latest = Some(elapsed);
    }

    pub fn snapshot(&self) -> ActivationLatencySnapshot {
        let mut ordered = [Duration::ZERO; ACTIVATION_SAMPLE_CAPACITY];
        ordered[..self.len].copy_from_slice(&self.samples[..self.len]);
        ordered[..self.len].sort_unstable();
        let p95 = if self.len == 0 {
            None
        } else {
            let nearest_rank = (self.len * 95).div_ceil(100);
            Some(ordered[nearest_rank.saturating_sub(1)])
        };

        ActivationLatencySnapshot {
            total_samples: self.total_samples,
            retained_samples: self.len,
            latest: self.latest,
            p95,
        }
    }
}

/// A point-in-time, allocation-free latency report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivationLatencySnapshot {
    pub total_samples: u64,
    pub retained_samples: usize,
    pub latest: Option<Duration>,
    pub p95: Option<Duration>,
}

/// Output of one renderer-independent egui frame construction.
///
/// This is deliberately callable without a window or GPU. Native drawing uses
/// the exact same function, and headless callers can inspect `output.shapes` to
/// verify what text and widgets the next presented frame contains.
pub struct NativeUiFrame {
    pub output: egui::FullOutput,
    pub commands: Vec<UiCommand>,
}

impl fmt::Debug for NativeUiFrame {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeUiFrame")
            .field("shape_count", &self.output.shapes.len())
            .field("commands", &self.commands)
            .finish_non_exhaustive()
    }
}

/// Event delivered by [`NativeLauncher::run`] on the UI thread.
///
/// Not [`Eq`], because [`UiCommand`] is not: a page's pointer event carries
/// float coordinates.
#[derive(Debug)]
pub enum NativeLauncherEvent {
    /// A platform activation request has reached the native event loop.
    ///
    /// The host should activate its existing `LauncherViewModel` and submit
    /// the coalesced frame through `NativeLauncherHandle`.
    Activated,
    /// Keyboard or pointer input translated to the existing command contract.
    ///
    /// `session` scopes effects such as hiding after a successful action. A
    /// late command from an older activation must never hide a newer one.
    Command { session: u64, command: UiCommand },
    TypedInput {
        session: u64,
        submission: crate::TypedInputSubmission,
    },
    /// A provider driver has an answer waiting for the UI thread to merge.
    ///
    /// Carries nothing: the answer itself lives in the driver the host will
    /// poll, and this event says only that polling is now worth doing. It is
    /// inert with respect to visibility — it neither shows nor hides the
    /// window — and it is delivered only for the session that is currently
    /// active, so an answer belonging to a dismissed or superseded activation
    /// is dropped rather than merged into a newer one.
    ProviderAnswer,
    /// Process-scoped action terminals are ready to drain, including while
    /// hidden. This notification never activates or presents the launcher.
    ActionCompletion,
    /// Applied host appearance, including an honest unknown-system fallback.
    AppearanceChanged(crate::appearance::ResolvedAppearance),
}

/// Creates an egui context configured with the launcher's shared visual tokens.
pub fn create_launcher_context() -> egui::Context {
    let context = egui::Context::default();
    set_launcher_appearance(&context, &crate::appearance::ResolvedAppearance::default());
    context.data_mut(|data| {
        data.insert_temp(
            navigation_id(),
            Arc::new(crate::navigation::CompiledNavigation::default()),
        )
    });
    context
}

fn observed_system_theme(theme: Option<winit::window::Theme>) -> crate::appearance::SystemTheme {
    match theme {
        Some(winit::window::Theme::Light) => crate::appearance::SystemTheme::Light,
        Some(winit::window::Theme::Dark) => crate::appearance::SystemTheme::Dark,
        None => crate::appearance::SystemTheme::Unknown,
    }
}

fn appearance_id() -> egui::Id {
    egui::Id::new("crikey-resolved-appearance")
}

/// Installs a changed immutable appearance; OS pixels-per-point remain independent.
pub fn set_launcher_appearance(context: &egui::Context, appearance: &crate::appearance::ResolvedAppearance) {
    theme::install(context, appearance);
    context.data_mut(|data| data.insert_temp(appearance_id(), Arc::new(*appearance)));
}

fn resolved_appearance(context: &egui::Context) -> Arc<crate::appearance::ResolvedAppearance> {
    context
        .data(|data| data.get_temp(appearance_id()))
        .expect("launcher context owns resolved appearance")
}

/// Retires the current frame's page, web, and typed-preview texture ownership.
///
/// Call on hide, when no next frame will sweep invisible content. Returned IDs
/// must also be freed by a GPU consumer immediately; egui records their normal
/// free deltas for consumers that resume by building another frame.
pub fn release_launcher_textures(context: &egui::Context) -> Vec<egui::TextureId> {
    standard_render::clear_pointer_gesture(context);
    let mut retired = Vec::new();
    if let Some(cache) = context.data(|data| data.get_temp::<Arc<Mutex<PageTextures>>>(page_textures_id())) {
        retired.extend(lock_recover(&cache).by_content.values().map(TextureHandle::id));
    }
    if let Some(cache) =
        context.data(|data| data.get_temp::<Arc<Mutex<Option<WebTexture>>>>(web_texture_id()))
    {
        let cache = lock_recover(&cache);
        if let Some(texture) = cache.as_ref() {
            retired.push(texture.handle.id());
        }
    }
    if let Some(id) = preview_render::release_texture(context) {
        retired.push(id);
    }
    release_page_textures(context);
    release_web_texture(context);
    clear_web_page_geometry(context);
    retired
}

/// Builds one immutable launcher frame by calling [`egui::Context::run`].
///
/// Text editing and pointer actions are returned as existing [`UiCommand`]
/// values. This function does not retain a query, selection, or action state;
/// the supplied [`ViewModel`] remains the sole frame state.
///
/// Ordered input and widget effects come from the first egui pass. Extra
/// layout passes may refine the reported page size, but never replay input.
pub fn build_launcher_frame(context: &egui::Context, input: RawInput, model: &ViewModel) -> NativeUiFrame {
    build_launcher_frame_with_transparency(
        context,
        input,
        model,
        false,
        false,
        &mut crate::typed_input::TypedEditor::default(),
        &mut Vec::new(),
    )
}

// Indexed alongside the unmodified egui stream, never exposed to document
// editors. egui-winit 0.29.1 intentionally drops Super off macOS.
#[derive(Debug, Clone, Default)]
pub(crate) struct NativeNavigationInput(Vec<(usize, NativeKeyInput)>);

#[derive(Debug, Clone)]
pub(crate) struct NativeKeyInput {
    pub modifiers: crikey_platform::Modifiers,
    navigation: Option<Arc<crate::navigation::CompiledNavigation>>,
    // The adapter emitted text for this key, even if an editor now owns it.
    text: bool,
    // That original text still immediately follows the key in this stream.
    paired_text: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct NativeEventStream {
    pub events: Vec<egui::Event>,
    pub native: NativeNavigationInput,
}

impl NativeEventStream {
    pub(crate) fn push(&mut self, event: egui::Event, key: Option<NativeKeyInput>) {
        if let Some(key) = key {
            self.native.0.push((self.events.len(), key));
        }
        self.events.push(event);
    }
}

pub(crate) fn swap_native_input(
    context: &egui::Context,
    native: NativeNavigationInput,
) -> NativeNavigationInput {
    context.data_mut(|data| {
        let previous = data
            .remove_temp::<NativeNavigationInput>(native_navigation_input_id())
            .unwrap_or_default();
        data.insert_temp(native_navigation_input_id(), native);
        previous
    })
}

pub(crate) fn native_plain_enter(context: &egui::Context) -> bool {
    let native = context.data_mut(|data| {
        data.remove_temp::<NativeNavigationInput>(native_navigation_input_id())
            .unwrap_or_default()
    });
    let pressed = context.input(|input| {
        input.events.iter().enumerate().any(|(index, event)| {
            let egui::Event::Key {
                key: egui::Key::Enter,
                pressed: true,
                modifiers,
                ..
            } = event
            else {
                return false;
            };
            let modifiers = native.modifiers(index, *modifiers);
            !modifiers.ctrl && !modifiers.alt && !modifiers.shift && !modifiers.meta
        })
    });
    context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
    pressed
}

impl NativeNavigationInput {
    fn record(&mut self, events: &[egui::Event], start: usize, modifiers: ModifiersState) {
        for (index, event) in events.iter().enumerate().skip(start) {
            if matches!(event, egui::Event::Key { .. }) {
                let paired = matches!(events.get(index + 1), Some(egui::Event::Text(text)) if text.chars().any(|character| !character.is_control()));
                self.0.push((
                    index,
                    NativeKeyInput {
                        modifiers: crikey_platform::Modifiers {
                            ctrl: modifiers.control_key(),
                            alt: modifiers.alt_key(),
                            shift: modifiers.shift_key(),
                            meta: modifiers.super_key(),
                        },
                        navigation: None,
                        // Raw KeyEvent.text may be suppressed by egui-winit.
                        text: paired,
                        paired_text: paired,
                    },
                ));
            }
        }
    }

    fn bind_navigation(
        &mut self,
        events: &[egui::Event],
        start: usize,
        navigation: &Arc<crate::navigation::CompiledNavigation>,
    ) {
        let mut cursor = self.0.partition_point(|entry| entry.0 < start);
        for (index, event) in events.iter().enumerate().skip(start) {
            let egui::Event::Key { key, modifiers, .. } = event else {
                continue;
            };
            if self.0.get(cursor).is_none_or(|entry| entry.0 != index) {
                // Raw egui callers have no native adapter receipt. Preserve
                // their existing printable-key fallback; mere adjacency is
                // not proof that Escape, Ctrl+K or Ctrl+N produced the text.
                let text = matches!(events.get(index + 1), Some(egui::Event::Text(text)) if text.chars().any(|character| !character.is_control()));
                let paired = text
                    && !modifiers.ctrl
                    && !modifiers.command
                    && !modifiers.mac_cmd
                    && (*key == egui::Key::Space || key.symbol_or_name().len() == 1);
                self.0.insert(
                    cursor,
                    (
                        index,
                        NativeKeyInput {
                            modifiers: action_render::egui_navigation_modifiers(*modifiers),
                            navigation: None,
                            text,
                            paired_text: paired,
                        },
                    ),
                );
            }
            self.0[cursor]
                .1
                .navigation
                .get_or_insert_with(|| Arc::clone(navigation));
            cursor += 1;
        }
    }

    fn navigation<'a>(
        &'a self,
        index: usize,
        fallback: &'a crate::navigation::CompiledNavigation,
    ) -> &'a crate::navigation::CompiledNavigation {
        self.0
            .iter()
            .find(|entry| entry.0 == index)
            .and_then(|entry| entry.1.navigation.as_deref())
            .unwrap_or(fallback)
    }

    fn modifiers(&self, index: usize, fallback: egui::Modifiers) -> crikey_platform::Modifiers {
        self.0.iter().find(|entry| entry.0 == index).map_or_else(
            || action_render::egui_navigation_modifiers(fallback),
            |entry| entry.1.modifiers,
        )
    }

    fn text(&self, index: usize, fallback: bool) -> bool {
        self.0
            .iter()
            .find(|entry| entry.0 == index)
            .map_or(fallback, |entry| entry.1.text)
    }

    fn paired_text(&self, index: usize, fallback: bool) -> bool {
        self.0
            .iter()
            .find(|entry| entry.0 == index)
            .map_or(fallback, |entry| entry.1.paired_text)
    }

    fn append(&mut self, other: &mut Self, offset: usize) {
        self.0
            .extend(other.0.drain(..).map(|(index, key)| (index + offset, key)));
    }

    fn retain_events(
        &mut self,
        events: &mut Vec<egui::Event>,
        mut retain: impl FnMut(&mut egui::Event, Option<NativeKeyInput>) -> bool,
    ) {
        let mut old_index = 0;
        let mut new_index = 0;
        let mut cursor = 0;
        let mut previous_pair: Option<usize> = None;
        events.retain_mut(|event| {
            let entry = self
                .0
                .get(cursor)
                .filter(|entry| entry.0 == old_index)
                .map(|_| cursor);
            let exact = entry.map(|entry| self.0[entry].1.clone());
            let keep = retain(event, exact);
            if let Some(previous) = previous_pair.take() {
                if !keep {
                    self.0[previous].1.paired_text = false;
                }
            }
            if let Some(entry) = entry {
                let metadata = &mut self.0[entry];
                metadata.0 = if keep { new_index } else { usize::MAX };
                if keep && metadata.1.paired_text {
                    previous_pair = Some(entry);
                }
                cursor += 1;
            }
            old_index += 1;
            new_index += usize::from(keep);
            keep
        });
        self.0.retain(|entry| entry.0 != usize::MAX);
    }

    fn tail(&mut self, start: usize, end: usize) -> Self {
        let tail = Self(
            self.0
                .iter()
                .filter(|entry| entry.0 >= start)
                .map(|(index, key)| (index - start, key.clone()))
                .collect(),
        );
        self.0.retain(|entry| entry.0 < end);
        tail
    }
}

fn native_navigation_input_id() -> egui::Id {
    egui::Id::new("crikey-native-navigation-input")
}

/// Filter an editor-owned raw stream without changing the modifiers egui sees.
/// Originating paired text remains evidence of text input even after an editor
/// takes it; only a surviving pair may be retired beside a consumed host key.
pub(crate) fn retain_native_input(
    context: &egui::Context,
    events: &mut Vec<egui::Event>,
    mut retain: impl FnMut(&mut egui::Event, Option<crikey_platform::Modifiers>) -> bool,
) {
    route_native_input(context, events, |event, key| {
        retain(event, key.map(|key| key.modifiers))
    });
}

pub(crate) fn route_native_input(
    context: &egui::Context,
    events: &mut Vec<egui::Event>,
    retain: impl FnMut(&mut egui::Event, Option<NativeKeyInput>) -> bool,
) {
    let mut native = context.data_mut(|data| {
        data.remove_temp::<NativeNavigationInput>(native_navigation_input_id())
            .unwrap_or_default()
    });
    native.retain_events(events, retain);
    context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
}

#[derive(Clone)]
struct DeferredActionInput {
    token: u64,
    source: Arc<crate::ActionInputCheckpoint>,
    focus_ready: bool,
    settings_owner: Option<crate::settings_management::FocusOwner>,
    settings_traversal: bool,
    typed_focus: Option<egui::Id>,
    events: Vec<egui::Event>,
    native: NativeNavigationInput,
    focus: Option<egui::Id>,
    focus_lifetime: Option<crate::ViewId>,
}

fn action_input_queue() -> egui::Id {
    egui::Id::new("crikey-action-input-tail")
}

/// A native close is a semantic boundary before the next paint. These events
/// all predate that boundary and still belong to Settings, not to the root
/// TextEdit that may receive genuinely later input before redraw.
fn retire_settings_input(context: &egui::Context, input: &mut RawInput) {
    if crate::settings_management::has_editor_view(context) {
        input.events.clear();
        clear_action_input(context);
    }
    crate::settings_management::clear_editors(context);
}

fn queue_action_tail(
    context: &egui::Context,
    model: &ViewModel,
    events: Vec<egui::Event>,
    mut native: NativeNavigationInput,
    settings_traversal: bool,
) -> u64 {
    static NEXT_INPUT: AtomicU64 = AtomicU64::new(1);
    let token = NEXT_INPUT
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| next.checked_add(1))
        .expect("native input identity exhausted");
    let typed_focus = model
        .navigation
        .inline_arguments
        .as_ref()
        .and_then(|_| context.memory(|memory| memory.focused()));
    let focus = context.memory(|memory| memory.focused());
    let navigation = context.data(|data| {
        data.get_temp::<Arc<crate::navigation::CompiledNavigation>>(navigation_id())
            .expect("launcher context owns compiled navigation")
    });
    native.bind_navigation(&events, 0, &navigation);
    let settings_owner = model
        .settings_open
        .then(|| crate::settings_management::focused_owner(context, &model.navigation.settings_management))
        .flatten();
    context.data_mut(|data| {
        data.insert_temp(action_input_queue(), token);
        data.insert_temp(
            action_input_queue(),
            Some(DeferredActionInput {
                token,
                source: Arc::new(crate::ActionInputCheckpoint::of(model)),
                focus_ready: false,
                settings_owner,
                settings_traversal,
                typed_focus,
                events,
                native,
                focus,
                focus_lifetime: model.navigation.focus_lifetime,
            }),
        );
    });
    token
}

fn has_action_input(context: &egui::Context) -> bool {
    context.data(|data| data.get_temp::<u64>(action_input_queue()).is_some())
}

// Freeze the admitting map before publication, not the current recipient.
// Popup closure, editor traversal and receipt continuations can change that
// recipient later; the same key must still resolve under its ingress map.
fn apply_native_navigation(
    context: &egui::Context,
    input: &mut RawInput,
    navigation: &Arc<crate::navigation::CompiledNavigation>,
) {
    let previous =
        context.data(|data| data.get_temp::<Arc<crate::navigation::CompiledNavigation>>(navigation_id()));
    if let Some(previous) = previous.filter(|previous| previous != navigation) {
        context.data_mut(|data| {
            data.get_temp_mut_or_default::<NativeNavigationInput>(native_navigation_input_id())
                .bind_navigation(&input.events, 0, &previous);
        });
    }
    context.data_mut(|data| data.insert_temp(navigation_id(), Arc::clone(navigation)));
}

fn clear_action_input(context: &egui::Context) {
    context.data_mut(|data| {
        data.remove::<Option<DeferredActionInput>>(action_input_queue());
        data.remove::<u64>(action_input_queue());
        data.remove::<bool>(egui::Id::new("crikey-action-ime"));
        data.remove::<NativeNavigationInput>(native_navigation_input_id());
    });
}

/// Remove a host key from the focused editor's stream. The existing TextEdit
/// admits only its prefix; a host receipt, not an egui repaint, releases its tail.
fn prepare_action_input(
    context: &egui::Context,
    input: &mut RawInput,
    model: &ViewModel,
    native: &mut NativeNavigationInput,
) -> (Option<UiCommand>, bool, bool) {
    let editor = egui::Id::new("crikey-action-search");
    let navigation = context
        .data(|data| data.get_temp::<Arc<crate::navigation::CompiledNavigation>>(navigation_id()))
        .expect("launcher context owns compiled navigation");
    let focused = input.focused
        && !input
            .events
            .iter()
            .any(|event| matches!(event, egui::Event::WindowFocused(false)));
    let pending = context
        .data_mut(|data| data.remove_temp::<Option<DeferredActionInput>>(action_input_queue()))
        .flatten();
    context.data_mut(|data| data.remove::<u64>(action_input_queue()));
    let mut resumed = false;
    if let Some(mut pending) = pending {
        let receipt = model
            .input_receipt
            .as_ref()
            .filter(|receipt| receipt.token == pending.token);
        let owner = receipt.map_or(pending.source.as_ref(), |receipt| &receipt.owner);
        let editor_owned = model.action_panel.as_ref().is_none_or(|panel| {
            pending
                .source
                .panel
                .as_ref()
                .is_none_or(|before| before.focus_token() != panel.focus_token())
                || context.memory(|memory| memory.focused() == Some(editor))
        });
        let valid = focused
            && (owner.view != pending.source.view
                || owner.typed != pending.source.typed
                || (pending.focus == context.memory(|memory| memory.focused())
                    && pending.focus_lifetime == model.navigation.focus_lifetime))
            && editor_owned
            && (!model.settings_open
                || !pending.focus_ready && !pending.settings_traversal
                || crate::settings_management::focused_owner(context, &model.navigation.settings_management)
                    == pending.settings_owner)
            && (owner.typed.is_none()
                || (owner.typed != pending.source.typed && !pending.focus_ready)
                || context.memory(|memory| memory.focused() == pending.typed_focus))
            && receipt.is_none_or(|receipt| receipt.accepted)
            && owner.matches(crate::CurrentInputState {
                view: model.view,
                generation: model.generation,
                query: &model.query,
                row: model.rows.get(model.selected),
                panel: model.action_panel.as_ref(),
                preview_focus: (model.preview.focused, model.preview.detail),
                standard: model.navigation.standard.as_ref(),
                standard_refresh_pending: model.navigation.standard_refresh_pending,
                typed: model.navigation.inline_arguments.as_ref(),
            });
        if valid {
            pending.native.append(native, pending.events.len());
            pending.events.append(&mut input.events);
            let new_editor = model.settings_open && owner.view != pending.source.view
                || owner.typed.is_some() && owner.typed != pending.source.typed;
            if receipt.is_none() || ((new_editor || pending.settings_traversal) && !pending.focus_ready) {
                // Establish the replacement surface's ordinary editor focus
                // once before delivering the retained stream.
                let establish_focus = receipt.is_some();
                pending.focus_ready |= establish_focus;
                context.data_mut(|data| {
                    data.insert_temp(action_input_queue(), pending.token);
                    data.insert_temp(action_input_queue(), Some(pending));
                });
                if establish_focus {
                    context.request_repaint();
                }
                return (None, true, false);
            }
            if model.action_panel.is_some() {
                context.memory_mut(|memory| memory.request_focus(editor));
            } else if !model.settings_open
                && model.navigation.inline_arguments.is_none()
                && model.page.is_none()
                && !model.preview.focused
            {
                context.memory_mut(|memory| memory.request_focus(query_edit_id()));
            }
            input.events = pending.events;
            *native = pending.native;
            resumed = true;
        } else {
            // Only the obsolete suffix is retired. Distinct newer keys were
            // held by native ingress too, and still belong to the current view.
            resumed = focused && !input.events.is_empty();
            if resumed {
                if model.action_panel.is_some() {
                    context.memory_mut(|memory| memory.request_focus(editor));
                } else if !model.settings_open
                    && model.navigation.inline_arguments.is_none()
                    && model.page.is_none()
                    && !model.preview.focused
                {
                    context.memory_mut(|memory| memory.request_focus(query_edit_id()));
                }
            }
        }
    }
    if focused && model.settings_open {
        if let Some(index) = input.events.iter().position(|event| {
            matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Tab,
                    pressed: true,
                    ..
                }
            )
        }) {
            if index > 0 {
                // Admit the actual owner's prefix before egui derives Tab's
                // traversal. An isolated TextEdit must not consume that pending
                // traversal while temporarily reclaiming its prefix stream.
                let events = input.events.split_off(index);
                let tail_native = native.tail(index, index);
                queue_action_tail(context, model, events, tail_native, false);
                return (Some(UiCommand::UserActivity), false, resumed);
            }
            if index + 1 < input.events.len() {
                // The actual egui focus ring establishes the suffix owner.
                let events = input.events.split_off(index + 1);
                let tail_native = native.tail(index + 1, index + 1);
                queue_action_tail(context, model, events, tail_native, true);
                return (Some(UiCommand::UserActivity), false, resumed);
            }
        }
    }
    // Pages own teardown; inline arguments own their private editor stream.
    if !focused || model.navigation.inline_arguments.is_some() || model.page.is_some() {
        return (None, false, resumed);
    }
    if model.action_panel.is_some() && !context.memory(|memory| memory.focused() == Some(editor)) {
        return (None, false, resumed);
    }
    if scope_owns_keyboard(context) {
        return (None, false, resumed);
    }
    let mut composing = context.data(|data| {
        data.get_temp::<bool>(egui::Id::new("crikey-action-ime"))
            .unwrap_or(false)
    });
    let mut owner = navigation_owner(context, Some(model));
    let collection_query = is_standard_collection(model)
        && model.action_panel.is_none()
        && context.memory(|memory| memory.focused() == Some(query_edit_id()));
    let mut boundary = None;
    for (index, event) in input.events.iter().enumerate() {
        if collection_query
            && matches!(
                event,
                egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Ime(_)
            )
        {
            owner = crate::navigation::NavigationOwner::Query;
        }
        match event {
            egui::Event::Ime(egui::ImeEvent::Enabled) => composing = true,
            egui::Event::Ime(egui::ImeEvent::Preedit(text)) => composing |= !text.is_empty(),
            egui::Event::Ime(egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled) => composing = false,
            egui::Event::Key {
                key,
                modifiers,
                pressed: true,
                ..
            } if !composing => {
                // AltGr belongs to this key's text, not unrelated typing later
                // in the same coalesced native batch.
                let platform = native.modifiers(index, *modifiers);
                let navigation = native.navigation(index, &navigation);
                if scope_opening_key(context, model, event, Some(platform), owner, Some(navigation)) {
                    // The popup owns the rest of this ordered stream, including
                    // arrows coalesced before its first paint.
                    break;
                }
                let altgr_text = native.text(index, matches!(input.events.get(index + 1), Some(egui::Event::Text(text)) if text.chars().any(|character| !character.is_control())));
                if platform.ctrl && platform.alt && altgr_text {
                    continue;
                }
                let Some(command) =
                    deferred_navigation_key(context, *key, platform, model, navigation, owner)
                else {
                    continue;
                };
                // TextEdit admits the prefix and owns the activation suffix.
                if matches!(
                    command,
                    UiCommand::ActivateSelectedAction
                        | UiCommand::ExecuteDefault
                        | UiCommand::StandardActivate { .. }
                ) {
                    break;
                }
                let text_key = native.paired_text(
                    index,
                    !modifiers.ctrl
                        && !modifiers.command
                        && !modifiers.mac_cmd
                        && (*key == egui::Key::Space || key.symbol_or_name().len() == 1),
                );
                boundary = Some((index, command, text_key));
                break;
            }
            _ => {}
        }
    }
    let Some((index, command, text_key)) = boundary else {
        return (None, false, resumed);
    };
    // egui-winit emits a printable key's Text immediately after its Key.
    // Both belong to the consumed shortcut, not to the receipt's editor tail.
    let paired_text = text_key && matches!(input.events.get(index + 1), Some(egui::Event::Text(_)));
    let tail_start = index + 1 + usize::from(paired_text);
    let events = input.events.split_off(tail_start);
    let tail_native = native.tail(tail_start, index);
    input.events.truncate(index);
    if !events.is_empty() {
        queue_action_tail(context, model, events, tail_native, false);
    }
    (Some(command), false, resumed)
}

fn build_launcher_frame_with_transparency(
    context: &egui::Context,
    mut input: RawInput,
    model: &ViewModel,
    transparent: bool,
    native_web_input: bool,
    editor: &mut crate::typed_input::TypedEditor,
    typed_submissions: &mut Vec<crate::TypedInputSubmission>,
) -> NativeUiFrame {
    let settings_input = crate::settings_management::capture_input(context);
    crate::settings_management::retire_editors(context, model);
    if !native_web_input
        && model.page.as_ref().is_some_and(|page| {
            page.frame.web.is_some() && page.web_surface_id.is_some_and(|surface_id| surface_id != 0)
        })
    {
        // Seed from the preceding frame, before egui folds this batch into
        // its final pointer position. A wheel before the batch's first motion
        // must not be delivered at the position of a later motion.
        let previous_position = context.input(|state| state.pointer.hover_pos());
        let retained = web_frame_pointer(context);
        let mut pointer = lock_recover(&retained);
        if pointer.position.is_none() && !pointer.departed {
            pointer.position = previous_position;
        }
    }
    let mut native = context.data_mut(|data| {
        data.remove_temp::<NativeNavigationInput>(native_navigation_input_id())
            .unwrap_or_default()
    });
    let navigation = context
        .data(|data| data.get_temp::<Arc<crate::navigation::CompiledNavigation>>(navigation_id()))
        .expect("launcher context owns compiled navigation");
    native.bind_navigation(&input.events, 0, &navigation);
    let (action_boundary, waiting_for_input, resumed_input) =
        prepare_action_input(context, &mut input, model, &mut native);
    context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
    crate::settings_management::prepare_input(
        context,
        &mut input,
        &model.navigation.settings_management,
        model.settings_open,
        settings_input,
    );
    // Capture the admitted owner after continuation transfers, before egui
    // derives focus traversal from this frame's surviving input.
    let input_focus = context.memory(|memory| memory.focused());
    context.data_mut(|data| data.insert_temp(input_focus_id(), input_focus));
    let mut commands = Vec::new();
    let mut pass_commands = Vec::new();
    let mut first_pass = true;
    let mut scope_close = None;
    let typed_input = model.navigation.inline_arguments.as_ref().filter(|_| {
        !model.settings_open && model.page.is_none() && !model.navigation.standard_refresh_pending
    });
    let outer_popup_target = (!model.navigation.scopes.is_empty()
        || model.navigation.selected_scope.is_some())
    .then(|| context.data(|data| data.get_temp::<egui::Rect>(scope_picker_id())))
    .flatten();
    editor.prepare_input(context, &mut input, typed_input, outer_popup_target);
    let output = context.run(input, |context| {
        standard_render::retire_pointer_gesture(context, model, first_pass);
        pass_commands.clear();
        let pass_scope_close = draw_launcher(
            context,
            model,
            &mut pass_commands,
            transparent,
            TypedInputPass {
                editor,
                submissions: typed_submissions,
                admit_input: first_pass,
            },
            native_web_input,
        );
        if first_pass {
            scope_close = pass_scope_close;
            // egui 0.29 drains RawInput events into the first pass only.
            // Preserve that pass's ordered effects, including equal events and
            // consumed shortcuts, query edits, settings commits and focus.
            std::mem::swap(&mut commands, &mut pass_commands);
            first_pass = false;
        } else {
            // Further passes refine layout, not user intent. Only the latest
            // viewport measurement supersedes first-pass work. Keep its slot
            // before page input, and retain a first-pass-only measurement when
            // report_page_size's cache suppresses an unchanged later one.
            for command in pass_commands.drain(..) {
                if matches!(command, UiCommand::ResizePage { .. }) {
                    if let Some(resize) = commands
                        .iter_mut()
                        .find(|command| matches!(command, UiCommand::ResizePage { .. }))
                    {
                        *resize = command;
                    } else {
                        commands.push(command);
                    }
                }
            }
        }
    });
    if let Some(ScopeInputClose { continuation }) = scope_close {
        // egui applies cardinal arrow focus in end_pass, after widget paint.
        // Finalize this actual first-pass close only after every pass completes.
        context.memory_mut(|memory| memory.request_focus(query_edit_id()));
        if let Some(token) = continuation {
            context.data_mut(|data| {
                if let Some(Some(mut pending)) =
                    data.remove_temp::<Option<DeferredActionInput>>(action_input_queue())
                {
                    if pending.token == token {
                        pending.focus = Some(query_edit_id());
                    }
                    data.insert_temp(action_input_queue(), Some(pending));
                }
            });
        }
        context.request_repaint();
    }
    if let Some(surface) = &model.navigation.standard {
        for command in &mut commands {
            let action = match command {
                UiCommand::ActivateAction {
                    target: crate::ActionTarget::Result { owner, item },
                    identity: crate::ActionIdentity::Plugin(action),
                } => Some((owner.clone(), item.clone(), Some(action.clone()))),
                UiCommand::ActivateAction {
                    target: crate::ActionTarget::Result { owner, item },
                    identity: crate::ActionIdentity::Actionless,
                } => Some((owner.clone(), item.clone(), None)),
                _ => None,
            };
            if let Some((owner, item, action)) = action {
                *command = UiCommand::StandardActivate {
                    context: surface.context.clone(),
                    executable: crikey_core::structured_arguments::ExecutableKey {
                        target: crikey_core::structured_arguments::OwnedItem { owner, item },
                        action,
                    },
                };
            }
        }
    }
    if model.settings_open || waiting_for_input && model.navigation.inline_arguments.is_some() {
        let settings_owner = model
            .settings_open
            .then(|| {
                crate::settings_management::focused_owner(context, &model.navigation.settings_management)
            })
            .flatten();
        let typed_focus = model
            .navigation
            .inline_arguments
            .as_ref()
            .and_then(|_| context.memory(|memory| memory.focused()));
        let focus = context.memory(|memory| memory.focused());
        context.data_mut(|data| {
            if let Some(Some(mut pending)) =
                data.remove_temp::<Option<DeferredActionInput>>(action_input_queue())
            {
                if pending.focus_ready || pending.settings_traversal {
                    pending.settings_owner = settings_owner;
                    pending.typed_focus = typed_focus;
                    pending.focus = focus;
                }
                data.insert_temp(action_input_queue(), Some(pending));
            }
        });
    }
    if waiting_for_input {
        commands.clear();
    } else {
        let host_boundary = action_boundary.is_some();
        if let Some(command) = action_boundary {
            // The splitter removed this admitted key before egui saw input.
            // Retire after painting its prefix too: a first click in that
            // prefix must not survive the later semantic key's host handoff.
            standard_render::clear_pointer_gesture(context);
            collection_navigation_after_command(Some(context), Some(model), &command);
            commands.push(command);
        }
        if host_boundary {
            // Source widgets may surrender focus during their last paint.
            // Retain that completed pass's owner, not its pre-layout focus.
            let focus = context.memory(|memory| memory.focused());
            context.data_mut(|data| {
                if let Some(Some(mut pending)) =
                    data.remove_temp::<Option<DeferredActionInput>>(action_input_queue())
                {
                    pending.focus = focus;
                    data.insert_temp(action_input_queue(), Some(pending));
                }
            });
        }
        let edited_action_query = model.action_panel.is_some()
            && commands.len() > 1
            && commands
                .iter()
                .any(|command| matches!(command, UiCommand::SetActionQuery(_)));
        let ordered = resumed_input
            || has_action_input(context)
            || (host_boundary && commands.len() > 1)
            || (edited_action_query
                && (host_boundary
                    || commands.iter().any(|command| {
                        matches!(
                            command,
                            UiCommand::ActivateSelectedAction
                                | UiCommand::ActivateAction { .. }
                                | UiCommand::StandardActivate { .. }
                                | UiCommand::StandardDoubleClick { .. }
                        )
                    })));
        if ordered && !commands.is_empty() {
            let continuation = context.data(|data| data.get_temp::<u64>(action_input_queue()));
            commands = vec![UiCommand::ApplyInputBatch {
                continuation,
                source: Arc::new(crate::ActionInputCheckpoint::of(model)),
                commands,
            }];
        }
    }
    context.data_mut(|data| data.remove::<NativeNavigationInput>(native_navigation_input_id()));
    NativeUiFrame { output, commands }
}

#[derive(Debug)]
enum NativeEvent {
    Activate { session: u64, requested_at: Instant },
    Toggle { session: u64 },
    Hide { session: u64 },
    FrameReady { session: u64 },
    ProviderAnswer { session: u64 },
    ActionCompletion,
    RepaintAfter(Duration),
    DriverError(String),
    Appearance(crate::appearance::AppearancePreferences),
    Navigation(Arc<crate::navigation::CompiledNavigation>),
    Exit,
}

struct EventProxy {
    inner: EventLoopProxy<NativeEvent>,
}

impl EventProxy {
    fn new(inner: EventLoopProxy<NativeEvent>) -> Self {
        Self { inner }
    }

    fn send(&self, event: NativeEvent) -> Result<(), RendererError> {
        self.inner
            .send_event(event)
            .map_err(|_| RendererError::EventLoopClosed)
    }
}

#[derive(Debug)]
struct PendingFrame {
    session: u64,
    model: ViewModel,
}

#[derive(Debug, Default)]
struct FrameMailbox {
    latest: Option<PendingFrame>,
    wake_session: Option<u64>,
    /// The session an unconsumed [`NativeEvent::ProviderAnswer`] was announced
    /// for, coalescing answer wakes exactly as `wake_session` coalesces frame
    /// wakes: several drivers can answer before the loop next runs, and the
    /// host merges all of them in one turn, so a second event would only make
    /// the loop turn again for nothing. It is a separate flag rather than a
    /// share of `wake_session` because a frame wake and an answer wake mean
    /// different things — "draw this" against "merge, then decide what to
    /// draw" — and one must never swallow the other.
    answer_session: Option<u64>,
    /// The host-owned half of the view model, and the session it was published
    /// for.
    ///
    /// It lives under the mailbox lock rather than beside it because a provider
    /// frame reads it and inserts in one step: with a second lock, a provider
    /// could read an open panel, lose the race to a host frame that closed it,
    /// and then overwrite the closed frame with the stale open one. The session
    /// tag is what stops a panel left over from a dismissed activation
    /// reappearing over the next one, which has not published a host frame yet.
    overlay: Overlay,
    overlay_session: Option<u64>,
    /// Root query floor and retired covered work, scoped by `overlay_session`.
    host_generation: Option<crikey_core::Generation>,
    retired_generation: Option<crikey_core::Generation>,
}

const VISIBLE_BIT: u64 = 1;
const SESSION_SHIFT: u32 = 1;

const fn lifecycle_state(session: u64, visible: bool) -> u64 {
    (session << SESSION_SHIFT) | visible as u64
}

const fn lifecycle_session(state: u64) -> u64 {
    state >> SESSION_SHIFT
}

const fn lifecycle_visible(state: u64) -> bool {
    state & VISIBLE_BIT != 0
}

#[derive(Debug)]
struct SharedState {
    lifecycle: AtomicU64,
    frames: Mutex<FrameMailbox>,
    latency: Mutex<ActivationLatencyTracker>,
    action_wake_pending: AtomicBool,
}

/// The part of a frame that belongs to the host rather than to a query.
///
/// Provider drivers publish straight to the renderer from their own threads,
/// and the view model they build describes results only: it knows nothing
/// about a settings panel the user opened a moment ago. Taken at face value,
/// the first suggestion to arrive would blank that panel under the user's
/// hands.
#[derive(Debug, Clone)]
struct Overlay {
    view: Option<crate::ViewId>,
    input_receipt: Option<Arc<crate::ActionInputReceipt>>,
    action_panel: Option<Arc<crate::ActionPanel>>,
    root_selection_revision: u64,
    settings_open: bool,
    settings: Arc<[SettingRow]>,
    setting_edits: Arc<[crate::SettingEditOutcome]>,
    command_management: Arc<[ResultRow]>,
    settings_focus: Option<String>,
    /// Whether the footer draws its hint line, and whether the window is
    /// rounded. Both are preferences the host read from configuration and no
    /// provider knows anything about. Left out of the overlay, a user who
    /// turned either off would watch it come back on the first suggestion that
    /// arrived.
    show_hints: bool,
    rounded_corners: bool,
    /// The plugin-drawn surface the user is looking at. Host-owned for the
    /// same reason: a provider frame describes results and knows nothing about
    /// a page, so leaving it out would blank the page the moment any plugin
    /// answered a query behind it.
    page: Option<PageSurface>,
    preview: crate::PreviewPane,
    navigation: crate::NavigationPresentation,
}

impl Default for Overlay {
    /// Written out rather than derived, because both flags derive to the wrong
    /// answer: the hint line is shown and the window is rounded unless a user
    /// has said otherwise, and `false` is what the derive would supply.
    fn default() -> Self {
        Self {
            view: None,
            input_receipt: None,
            action_panel: None,
            root_selection_revision: 0,
            settings_open: false,
            settings: Arc::from([] as [SettingRow; 0]),
            setting_edits: Arc::default(),
            command_management: Arc::default(),
            settings_focus: None,
            show_hints: true,
            rounded_corners: true,
            page: None,
            preview: crate::PreviewPane::default(),
            navigation: Default::default(),
        }
    }
}

/// Who composed a frame, and therefore who owns its overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameSource {
    /// The UI thread's retained view model: the whole frame, overlay included.
    Host,
    /// A provider driver's results-only frame.
    Provider,
}

/// Remembers the host-owned half of a frame the host itself composed.
fn record_overlay(mailbox: &mut FrameMailbox, session: u64, model: &ViewModel) {
    if mailbox.overlay_session != Some(session) {
        mailbox.retired_generation = None;
    }
    mailbox.host_generation = Some(model.generation);
    if model.settings_open || model.page.is_some() || model.navigation.standard_route {
        mailbox.retired_generation = Some(
            mailbox
                .retired_generation
                .map_or(model.generation, |floor| floor.max(model.generation)),
        );
    }
    let action_panel = match (&mailbox.overlay.action_panel, &model.action_panel) {
        (Some(retained), Some(incoming))
            if mailbox.overlay_session == Some(session)
                && retained.focus_token() == incoming.focus_token()
                && retained.invalidation().is_some() =>
        {
            Some(retained.clone())
        }
        _ => model.action_panel.clone(),
    };
    mailbox.overlay = Overlay {
        view: model.view,
        input_receipt: model.input_receipt.clone(),
        action_panel,
        root_selection_revision: model.root_selection_revision,
        settings_open: model.settings_open,
        settings: Arc::clone(&model.settings),
        setting_edits: Arc::clone(&model.setting_edits),
        command_management: Arc::clone(&model.command_management),
        settings_focus: model.settings_focus.clone(),
        show_hints: model.show_hints,
        rounded_corners: model.rounded_corners,
        page: model.page.clone(),
        preview: model.preview.clone(),
        navigation: model.navigation.clone(),
    };
    mailbox.overlay_session = Some(session);
}

/// Only the host can admit a query into the current activation. Direct results
/// must match that exact nonzero generation on an uncovered root; providers
/// cannot establish a query by arriving before its host frame.
fn admits_results(mailbox: &FrameMailbox, session: u64, model: &ViewModel) -> bool {
    mailbox.overlay_session == Some(session)
        && model.generation != crikey_core::Generation::ZERO
        && mailbox.host_generation == Some(model.generation)
        && !mailbox.overlay.settings_open
        && mailbox.overlay.page.is_none()
        && !mailbox.overlay.navigation.standard_route
        && mailbox
            .retired_generation
            .is_none_or(|floor| model.generation > floor)
}

/// Puts this session's retained host overlay back onto a provider's frame.
///
/// An overlay published for an earlier session is not this session's business:
/// a new activation starts with no panel until the host says otherwise.
fn with_overlay(mailbox: &FrameMailbox, session: u64, model: &ViewModel) -> ViewModel {
    if mailbox.overlay_session != Some(session) {
        return model.clone();
    }
    let action_panel = mailbox.overlay.action_panel.clone();
    ViewModel {
        view: mailbox.overlay.view,
        input_receipt: mailbox.overlay.input_receipt.clone(),
        action_panel,
        root_selection_revision: mailbox.overlay.root_selection_revision,
        settings_open: mailbox.overlay.settings_open,
        settings: Arc::clone(&mailbox.overlay.settings),
        setting_edits: Arc::clone(&mailbox.overlay.setting_edits),
        command_management: Arc::clone(&mailbox.overlay.command_management),
        settings_focus: mailbox.overlay.settings_focus.clone(),
        show_hints: mailbox.overlay.show_hints,
        rounded_corners: mailbox.overlay.rounded_corners,
        page: mailbox.overlay.page.clone(),
        navigation: mailbox.overlay.navigation.clone(),
        // A provider frame lacks the exact logical selection/request admission
        // identity. Only the host-reconciled frame may carry typed preview.
        preview: crate::PreviewPane {
            ratio: mailbox.overlay.preview.ratio,
            focused: mailbox.overlay.preview.focused,
            detail: mailbox.overlay.preview.detail,
            ..Default::default()
        },
        ..model.clone()
    }
}

impl FrameMailbox {
    /// Reconciles admission and storage atomically under the mailbox lock.
    fn publish(&mut self, session: u64, model: &ViewModel, source: FrameSource) -> bool {
        let model = match source {
            FrameSource::Host => {
                record_overlay(self, session, model);
                let mut model = model.clone();
                model.action_panel = self.overlay.action_panel.clone();
                model
            }
            FrameSource::Provider => {
                if !admits_results(self, session, model) {
                    return false;
                }
                // Reconciliation is sticky under the mailbox lock. A later
                // publication cannot revive an already retired host panel.
                if !self.overlay.navigation.standard_route {
                    crate::reconcile_action_panel(
                        &mut self.overlay.action_panel,
                        &model.rows,
                        &self.overlay.command_management,
                    );
                }
                with_overlay(self, session, model)
            }
        };
        self.latest = Some(PendingFrame { session, model });
        true
    }
}

impl SharedState {
    fn snapshot(&self) -> u64 {
        self.lifecycle.load(Ordering::Acquire)
    }

    fn session(&self) -> u64 {
        lifecycle_session(self.snapshot())
    }

    fn is_visible(&self) -> bool {
        lifecycle_visible(self.snapshot())
    }

    fn is_visible_session(&self, session: u64) -> bool {
        self.snapshot() == lifecycle_state(session, true)
    }

    fn claim_activation(&self) -> Option<u64> {
        let mut current = self.snapshot();
        loop {
            if lifecycle_visible(current) {
                return None;
            }
            let session = lifecycle_session(current)
                .saturating_add(1)
                .min(u64::MAX >> SESSION_SHIFT);
            let activated = lifecycle_state(session, true);
            match self.lifecycle.compare_exchange_weak(
                current,
                activated,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(session),
                Err(observed) => current = observed,
            }
        }
    }

    fn claim_hide(&self, session: u64) -> bool {
        self.lifecycle
            .compare_exchange(
                lifecycle_state(session, true),
                lifecycle_state(session, false),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn cancel_activation(&self, session: u64) {
        let _ = self.lifecycle.compare_exchange(
            lifecycle_state(session, true),
            lifecycle_state(session, false),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    fn restore_visible(&self, session: u64) {
        let _ = self.lifecycle.compare_exchange(
            lifecycle_state(session, false),
            lifecycle_state(session, true),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    fn clear_frames(&self, session: u64) {
        let mut mailbox = lock_recover(&self.frames);
        if mailbox
            .latest
            .as_ref()
            .is_some_and(|frame| frame.session == session)
        {
            mailbox.latest = None;
        }
        if mailbox.wake_session == Some(session) {
            mailbox.wake_session = None;
        }
        // Admission tags prevent replay, but do not release the content owned
        // by an overlay. Retire only this session: a delayed hide must not
        // discard a newer activation's host-owned surface or query floor.
        if mailbox.overlay_session == Some(session) {
            mailbox.overlay = Overlay::default();
            mailbox.overlay_session = None;
            mailbox.host_generation = None;
            mailbox.retired_generation = None;
        }
    }

    /// Retires the pending wake for `session` without touching the frame it
    /// announced.
    ///
    /// A wake is a promise that exactly one `FrameReady` is on its way, and
    /// `submit_frame` stays silent while that promise is outstanding. Whoever
    /// consumes the `FrameReady` must therefore retire the promise even when
    /// it has no frame to draw, otherwise the mailbox is left permanently
    /// "already woken" and every later submission for that session is stored
    /// but never announced.
    fn acknowledge_wake(&self, session: u64) {
        let mut mailbox = lock_recover(&self.frames);
        if mailbox.wake_session == Some(session) {
            mailbox.wake_session = None;
        }
    }

    /// Claims the right to announce that a provider answer is waiting for
    /// `session`, returning false when an announcement is already outstanding.
    ///
    /// The same promise discipline `wake_session` uses, for the same reason: a
    /// driver may answer several times before the loop next runs, and every
    /// answer after the first would buy a wake the host has already been given.
    /// Nothing is lost by refusing them — the host polls the drivers when it
    /// runs, so the one announcement covers whatever has accumulated by then.
    fn claim_answer_wake(&self, session: u64) -> bool {
        let mut mailbox = lock_recover(&self.frames);
        if mailbox.answer_session == Some(session) {
            return false;
        }
        mailbox.answer_session = Some(session);
        true
    }

    /// Retires the outstanding answer announcement for `session`.
    ///
    /// Called before the host is given the event rather than after: merging is
    /// what makes the next answer worth announcing, and a promise still held
    /// while the host runs would swallow the wake for an answer that landed
    /// during the merge.
    fn acknowledge_answer_wake(&self, session: u64) {
        let mut mailbox = lock_recover(&self.frames);
        if mailbox.answer_session == Some(session) {
            mailbox.answer_session = None;
        }
    }

    fn claim_action_wake(&self) -> bool {
        !self.action_wake_pending.swap(true, Ordering::AcqRel)
    }

    fn acknowledge_action_wake(&self) {
        self.action_wake_pending.store(false, Ordering::Release);
    }

    fn clear_all_frames(&self) {
        let mut mailbox = lock_recover(&self.frames);
        mailbox.latest = None;
        mailbox.wake_session = None;
        mailbox.overlay = Overlay::default();
        mailbox.overlay_session = None;
        mailbox.host_generation = None;
        mailbox.retired_generation = None;
    }
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            lifecycle: AtomicU64::new(lifecycle_state(0, false)),
            frames: Mutex::new(FrameMailbox::default()),
            latency: Mutex::new(ActivationLatencyTracker::new()),
            action_wake_pending: AtomicBool::new(false),
        }
    }
}

/// Cross-thread control plane for the native event loop.
///
/// The handle is `Send + Sync` and cheap to clone. In particular, a platform
/// hotkey callback may call [`request_activation`](Self::request_activation):
/// it records the request time and does no work beyond
/// [`EventLoopProxy::send_event`]. The window, egui context, and GPU remain
/// confined to the event-loop thread.
#[derive(Clone)]
pub struct NativeLauncherHandle {
    proxy: Arc<EventProxy>,
    shared: Arc<SharedState>,
}

impl fmt::Debug for NativeLauncherHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeLauncherHandle")
            .field("visible", &self.is_visible())
            .field("session", &self.shared.session())
            .finish_non_exhaustive()
    }
}

impl NativeLauncherHandle {
    pub fn set_navigation(
        &self,
        navigation: Arc<crate::navigation::CompiledNavigation>,
    ) -> Result<(), RendererError> {
        self.proxy.send(NativeEvent::Navigation(navigation))
    }
    /// Applies validated logical appearance preferences without changing OS DPI.
    pub fn set_appearance(
        &self,
        preferences: crate::appearance::AppearancePreferences,
    ) -> Result<(), RendererError> {
        self.proxy.send(NativeEvent::Appearance(preferences))
    }

    /// Wakes the native event loop to show and focus the retained window.
    ///
    /// Repeated requests while already active are idempotent and do not start a
    /// second latency sample.
    pub fn request_activation(&self) -> Result<(), RendererError> {
        let Some(session) = self.shared.claim_activation() else {
            return Ok(());
        };
        let event = NativeEvent::Activate {
            session,
            requested_at: Instant::now(),
        };
        if let Err(error) = self.proxy.send(event) {
            self.shared.cancel_activation(session);
            return Err(error);
        }
        Ok(())
    }

    /// Toggles the launcher from a global-hotkey callback without polling.
    ///
    /// Closing is delivered to the host as [`UiCommand::Dismiss`] on the event
    /// loop thread before the native window hides, so the view model clears the
    /// session exactly as it does for Escape or an OS close request.
    pub fn request_toggle(&self) -> Result<(), RendererError> {
        loop {
            let state = self.shared.snapshot();
            if !lifecycle_visible(state) {
                return self.request_activation();
            }
            let session = lifecycle_session(state);
            if !self.shared.claim_hide(session) {
                continue;
            }
            if let Err(error) = self.proxy.send(NativeEvent::Toggle { session }) {
                self.shared.restore_visible(session);
                return Err(error);
            }
            return Ok(());
        }
    }

    /// Hides the retained window and drops any frame queued for this session.
    pub fn request_hide(&self) -> Result<(), RendererError> {
        loop {
            let state = self.shared.snapshot();
            if !lifecycle_visible(state) {
                return Ok(());
            }
            let session = lifecycle_session(state);
            if self.shared.claim_hide(session) {
                return self.finish_hide_request(session);
            }
        }
    }

    /// Hides only the activation that emitted a command.
    ///
    /// A successful action may finish after another hotkey press has opened a
    /// newer session. In that case this is deliberately a no-op.
    pub fn request_hide_session(&self, session: u64) -> Result<(), RendererError> {
        if !self.shared.claim_hide(session) {
            return Ok(());
        }
        self.finish_hide_request(session)
    }

    fn finish_hide_request(&self, session: u64) -> Result<(), RendererError> {
        self.shared.clear_frames(session);
        self.proxy.send(NativeEvent::Hide { session })
    }

    /// Tells the UI thread that a provider driver has an answer to merge.
    ///
    /// Some provider answers cannot be turned into a frame on the thread that
    /// produced them: the launcher's file search is ranked against the catalog,
    /// and the ranker lives on the UI thread. Those drivers park their answer
    /// and call this, and the host merges it on the next turn of the loop.
    ///
    /// Deliberately inert with respect to the window. It says "there is work to
    /// merge" and nothing about visibility: a hidden launcher has no session to
    /// merge into, so the announcement is dropped rather than allowed to wake
    /// one back up. Coalesced per session, so a burst of answers costs one
    /// wake; see [`SharedState::claim_answer_wake`].
    pub fn request_provider_answer(&self) -> Result<(), RendererError> {
        let state = self.shared.snapshot();
        if !lifecycle_visible(state) {
            return Ok(());
        }
        let session = lifecycle_session(state);
        if !self.shared.claim_answer_wake(session) {
            return Ok(());
        }
        if let Err(error) = self.proxy.send(NativeEvent::ProviderAnswer { session }) {
            self.shared.acknowledge_answer_wake(session);
            return Err(error);
        }
        Ok(())
    }

    /// Announces process-scoped terminal action work without touching session
    /// or visibility state. Every registered action endpoint uses this route,
    /// not the presentation-scoped provider-answer route.
    pub fn request_action_completion(&self) -> Result<(), RendererError> {
        if !self.shared.claim_action_wake() {
            return Ok(());
        }
        if let Err(error) = self.proxy.send(NativeEvent::ActionCompletion) {
            self.shared.acknowledge_action_wake();
            return Err(error);
        }
        Ok(())
    }

    /// Replaces the frame waiting for the UI thread with the newest immutable
    /// view model and wakes the loop at most once for that session.
    ///
    /// This is the host's path: `model` is the whole frame, overlay included,
    /// so what it says about the settings surface becomes what a later provider
    /// frame inherits.
    ///
    /// Replacing a pending frame preserves the view model's coalescing
    /// semantics; rows remain shared through their `Arc` when `model` is cloned.
    pub fn submit_frame(&self, model: &ViewModel) -> Result<(), RendererError> {
        self.enqueue(model, FrameSource::Host)
    }

    /// Publishes a results-only frame from a provider thread.
    ///
    /// A provider owns results, never settings or custom pages. Covered views
    /// reject direct frames entirely. Returning to the root requires a fresh
    /// generation, so queued pre-cover answers cannot overwrite the restored
    /// list after Back either.
    ///
    /// Always announces the stored provider outcome to the host, even when the
    /// renderer rejects this frame. A fresh return query can finish before the
    /// host publishes its uncovered frame; only the host can merge that answer.
    pub fn submit_results(&self, model: &ViewModel) -> Result<(), RendererError> {
        // Announce before taking the frame mailbox lock: rendering admission
        // must not decide whether the host drains the stored outcome. The
        // existing answer path keeps hidden sessions inert.
        self.request_provider_answer()?;
        self.enqueue(model, FrameSource::Provider)
    }

    /// Stores `model` as this session's pending frame, reconciling the overlay
    /// under the same lock that inserts it.
    ///
    /// Reading the overlay and inserting the frame have to be one step: split
    /// across two locks, a provider could read an open settings panel, lose the
    /// race to a host frame that closed it, and then overwrite that frame with
    /// the panel the user just dismissed.
    fn enqueue(&self, model: &ViewModel, source: FrameSource) -> Result<(), RendererError> {
        let state = self.shared.snapshot();
        if !lifecycle_visible(state) {
            return Ok(());
        }
        let session = lifecycle_session(state);
        let should_wake = {
            let mut mailbox = lock_recover(&self.shared.frames);
            if self.shared.snapshot() != state {
                return Ok(());
            }
            if !mailbox.publish(session, model, source) {
                return Ok(());
            }
            if mailbox.wake_session == Some(session) {
                false
            } else {
                mailbox.wake_session = Some(session);
                true
            }
        };

        if should_wake && self.proxy.send(NativeEvent::FrameReady { session }).is_err() {
            let mut mailbox = lock_recover(&self.shared.frames);
            if mailbox.wake_session == Some(session) {
                mailbox.wake_session = None;
            }
            return Err(RendererError::EventLoopClosed);
        }
        Ok(())
    }

    /// Requests a normal event-loop shutdown.
    pub fn request_exit(&self) -> Result<(), RendererError> {
        self.shared.lifecycle.fetch_and(!VISIBLE_BIT, Ordering::AcqRel);
        self.shared.clear_all_frames();
        self.proxy.send(NativeEvent::Exit)
    }

    pub fn is_visible(&self) -> bool {
        self.shared.is_visible()
    }

    /// Whether a presentation effect still belongs to this exact activation.
    pub fn is_visible_session(&self, session: u64) -> bool {
        self.shared.is_visible_session(session)
    }

    /// Reports process-lifetime count plus p95 over the fixed retained ring.
    pub fn activation_latency(&self) -> ActivationLatencySnapshot {
        lock_recover(&self.shared.latency).snapshot()
    }
}

impl LauncherWindow for NativeLauncherHandle {
    fn show(&mut self) {
        let _ = self.request_activation();
    }

    fn hide(&mut self) {
        let _ = self.request_hide();
    }

    fn is_visible(&self) -> bool {
        NativeLauncherHandle::is_visible(self)
    }

    fn present(&mut self, model: &ViewModel) {
        let _ = self.submit_frame(model);
    }
}

/// Owns the non-returning native event loop.
///
/// Construct this on the process main thread and only once. `winit` requires
/// creation and execution on that same thread on every supported desktop, and
/// macOS additionally requires it to be the application main thread. Obtain a
/// cloneable [`NativeLauncherHandle`] before calling [`run`](Self::run) to wire
/// hotkeys, search workers, and shutdown requests without polling.
pub struct NativeLauncher {
    event_loop: EventLoop<NativeEvent>,
    config: NativeLauncherConfig,
    handle: NativeLauncherHandle,
}

impl fmt::Debug for NativeLauncher {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeLauncher")
            .field("config", &self.config)
            .field("handle", &self.handle)
            .finish_non_exhaustive()
    }
}

impl NativeLauncher {
    /// Creates the event loop and its thread-safe proxy. The native window and
    /// GPU are created once in `resumed`, before queued activation events are
    /// dispatched, because `winit` only permits window creation there.
    pub fn new(config: NativeLauncherConfig) -> Result<Self, RendererError> {
        if config.width == 0 || config.height == 0 {
            return Err(RendererError::InvalidWindowSize {
                width: config.width,
                height: config.height,
            });
        }
        let event_loop = EventLoop::<NativeEvent>::with_user_event().build()?;
        let shared = Arc::new(SharedState::default());
        let handle = NativeLauncherHandle {
            proxy: Arc::new(EventProxy::new(event_loop.create_proxy())),
            shared,
        };
        Ok(Self {
            event_loop,
            config,
            handle,
        })
    }

    pub fn handle(&self) -> NativeLauncherHandle {
        self.handle.clone()
    }

    /// Runs without polling and delivers activation plus native input events.
    ///
    /// The callback executes on the event-loop thread. On `Activated`, it
    /// should activate the existing `LauncherViewModel`. On `Command`, it
    /// should apply the enclosed `UiCommand` and handle any returned
    /// `UiEffect`. After either event it should submit at most
    /// `LauncherViewModel::frame()` through a cloned handle. It must not await
    /// plugin work.
    pub fn run<F>(self, on_event: F) -> Result<(), RendererError>
    where
        F: FnMut(NativeLauncherEvent) + 'static,
    {
        let Self {
            event_loop,
            config,
            handle,
        } = self;
        let mut application = NativeApplication::new(config, handle, on_event);
        let event_result = event_loop.run_app(&mut application);
        if let Some(error) = application.terminal_error {
            Err(error)
        } else {
            event_result.map_err(RendererError::EventLoop)
        }
    }
}

#[derive(Debug, Default)]
struct NativeImeState {
    surface_id: Option<u64>,
    composing: bool,
}

impl NativeImeState {
    fn set_surface(&mut self, surface_id: Option<u64>) -> bool {
        if self.surface_id == surface_id {
            return false;
        }
        self.surface_id = surface_id;
        self.composing = false;
        true
    }

    fn update(&mut self, ime: &Ime) {
        self.composing = match ime {
            Ime::Preedit(text, _) => !text.is_empty(),
            Ime::Enabled | Ime::Commit(_) | Ime::Disabled => false,
        };
    }
}

/// Query server-owned input focus rather than winit's Grab/Ungrab-derived cache.
/// Failure is not permission to ignore focus loss.
#[cfg(target_os = "linux")]
fn x11_focus_within(connection: &impl x11rb::connection::Connection, window: u32) -> bool {
    use x11rb::protocol::xproto::ConnectionExt;
    let Some(mut focus) = connection
        .get_input_focus()
        .ok()
        .and_then(|reply| reply.reply().ok())
        .map(|reply| reply.focus)
    else {
        return false;
    };
    for _ in 0..64 {
        if focus == window {
            return true;
        }
        // None and PointerRoot are not launcher-owned keyboard focus.
        if focus <= 1 {
            return false;
        }
        let Some(parent) = connection
            .query_tree(focus)
            .ok()
            .and_then(|reply| reply.reply().ok())
            .map(|reply| reply.parent)
        else {
            return false;
        };
        if parent == focus {
            return false;
        }
        focus = parent;
    }
    false
}

#[cfg(all(test, target_os = "linux"))]
mod x11_focus_tests {
    use super::x11_focus_within;
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
        sync::mpsc,
        time::Duration,
    };
    use x11rb::{
        connection::Connection,
        protocol::xproto::{ConnectionExt, CreateWindowAux, GrabMode, GrabStatus, InputFocus, WindowClass},
    };

    #[test]
    fn server_input_focus_distinguishes_keyboard_grab_from_real_departure() {
        // Never borrow the user's display; Xvfb atomically selects this private one.
        struct Server(Child);
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut server = Server(
            Command::new("Xvfb")
                .args([
                    "-displayfd",
                    "1",
                    "-screen",
                    "0",
                    "800x600x24",
                    "-nolisten",
                    "tcp",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("focus authority regression requires private Xvfb"),
        );
        let descriptor = server.0.stdout.take().unwrap();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(descriptor).read_line(&mut line).map(|_| line);
            let _ = sender.send(result);
        });
        let number = receiver.recv_timeout(Duration::from_secs(20)).unwrap().unwrap();
        let display = format!(":{}", number.trim());
        let (connection, screen) = x11rb::connect(Some(&display)).unwrap();
        let root = connection.setup().roots[screen].root;
        let visual = connection.setup().roots[screen].root_visual;
        let owner = connection.generate_id().unwrap();
        let child = connection.generate_id().unwrap();
        let outside = connection.generate_id().unwrap();
        for (window, parent) in [(owner, root), (child, owner), (outside, root)] {
            connection
                .create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    window,
                    parent,
                    0,
                    0,
                    100,
                    100,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    visual,
                    &CreateWindowAux::new(),
                )
                .unwrap()
                .check()
                .unwrap();
            connection.map_window(window).unwrap().check().unwrap();
        }
        connection
            .set_input_focus(InputFocus::PARENT, child, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        assert!(
            x11_focus_within(&connection, owner),
            "a focused native descendant belongs to its launcher"
        );
        let grab = connection
            .grab_keyboard(false, root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(grab.status, GrabStatus::SUCCESS);
        assert!(
            x11_focus_within(&connection, owner),
            "keyboard Grab focus notifications do not transfer the server's input-focus target"
        );
        connection
            .ungrab_keyboard(x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        connection
            .set_input_focus(InputFocus::PARENT, outside, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        assert!(
            !x11_focus_within(&connection, owner),
            "actual outside focus must cancel capture and permit dismissal"
        );
        connection
            .set_input_focus(InputFocus::PARENT, x11rb::NONE, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        assert!(
            !x11_focus_within(&connection, owner),
            "missing focus is not a blanket exemption"
        );
    }
}

struct NativeApplication<F> {
    config: NativeLauncherConfig,
    proxy: Arc<EventProxy>,
    shared: Arc<SharedState>,
    graphics: Option<GraphicsState>,
    graphics_ready_at: Option<Instant>,
    frame: Option<ViewModel>,
    active_session: Option<u64>,
    pending_activation: Option<Instant>,
    modifiers: ModifiersState,
    /// Monotonic origin for engine event timestamps.
    input_started: Instant,
    /// Retain physical coordinates so a scale change without another cursor
    /// move cannot leave button and wheel events in the outgoing coordinate space.
    cursor_position: Option<PhysicalPosition<f64>>,
    web_pointer: WebPointerState,
    /// Composition is scoped to its document, not to the retained window.
    ime: NativeImeState,
    /// True once the compositor has told us this window holds the keyboard.
    ///
    /// Dismissal on focus loss is gated on this having been observed first: a
    /// headless or unfocusable backend that never sends `Focused(true)` (Xvfb
    /// with no window manager, which the launcher tests run under) would
    /// otherwise close the launcher the instant a stray `Focused(false)`
    /// arrived at startup.
    focused: bool,
    #[cfg(target_os = "linux")]
    x11_focus: std::cell::OnceCell<Option<x11rb::rust_connection::RustConnection>>,
    next_repaint: Option<Instant>,
    consecutive_surface_retries: u32,
    on_event: F,
    terminal_error: Option<RendererError>,
    exiting: bool,
    appearance: crate::appearance::AppearanceCache,
    navigation: Arc<crate::navigation::CompiledNavigation>,
}

impl<F> NativeApplication<F>
where
    F: FnMut(NativeLauncherEvent),
{
    fn new(config: NativeLauncherConfig, handle: NativeLauncherHandle, on_event: F) -> Self {
        Self {
            config,
            proxy: handle.proxy,
            shared: handle.shared,
            graphics: None,
            graphics_ready_at: None,
            frame: None,
            active_session: None,
            pending_activation: None,
            modifiers: ModifiersState::default(),
            input_started: Instant::now(),
            cursor_position: None,
            web_pointer: WebPointerState::default(),
            ime: NativeImeState::default(),
            focused: false,
            #[cfg(target_os = "linux")]
            x11_focus: std::cell::OnceCell::new(),
            next_repaint: None,
            consecutive_surface_retries: 0,
            on_event,
            terminal_error: None,
            exiting: false,
            appearance: crate::appearance::AppearanceCache::default(),
            navigation: Arc::new(crate::navigation::CompiledNavigation::default()),
        }
    }

    #[cfg(target_os = "linux")]
    fn x11_retains_input_focus(&self) -> bool {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let Some(window) = self
            .graphics
            .as_ref()
            .and_then(|graphics| graphics.window.window_handle().ok())
            .and_then(|handle| match handle.as_raw() {
                RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok(),
                RawWindowHandle::Xcb(handle) => Some(handle.window.get()),
                _ => None,
            })
        else {
            return false;
        };
        self.x11_focus
            .get_or_init(|| x11rb::connect(None).ok().map(|(connection, _)| connection))
            .as_ref()
            .is_some_and(|connection| x11_focus_within(connection, window))
    }

    fn host_key_command(&self, event: &KeyEvent) -> Option<UiCommand> {
        if self.active_session.is_none()
            || self.ime.composing
            || self.modifiers.control_key()
                && self.modifiers.alt_key()
                && event
                    .text
                    .as_ref()
                    .is_some_and(|text| text.chars().any(|character| !character.is_control()))
        {
            return None;
        }
        if self.graphics.as_ref().is_some_and(|graphics| {
            has_action_input(&graphics.egui_context)
                || event.state == ElementState::Pressed
                    && defer_scope_key(
                        &graphics.egui_context,
                        event.logical_key.as_ref(),
                        self.modifiers,
                        self.frame.as_ref(),
                    )
        }) {
            return None;
        }
        translate_keyboard(
            event.logical_key.as_ref(),
            event.state,
            self.modifiers,
            self.frame.as_ref(),
            self.graphics
                .as_ref()
                .is_some_and(|graphics| egui_popup_open(&graphics.egui_context)),
            &self.navigation,
            self.graphics
                .as_ref()
                .map_or(crate::navigation::NavigationOwner::Host, |graphics| {
                    navigation_owner(&graphics.egui_context, self.frame.as_ref())
                }),
        )
    }

    fn update_appearance(
        &mut self,
        preferences: crate::appearance::AppearancePreferences,
        system: crate::appearance::SystemTheme,
    ) {
        match self.appearance.update(preferences, system) {
            Ok(changed) => {
                if let Some(graphics) = self.graphics.as_ref().filter(|_| changed) {
                    set_launcher_appearance(&graphics.egui_context, self.appearance.resolved());
                    graphics.window.set_min_inner_size(Some(LogicalSize::new(
                        f64::from(theme::MIN_WINDOW_WIDTH),
                        f64::from(self.appearance.resolved().metrics().compact_window_height),
                    )));
                }
                if changed {
                    (self.on_event)(NativeLauncherEvent::AppearanceChanged(
                        *self.appearance.resolved(),
                    ));
                    self.request_redraw();
                }
            }
            Err(error) => eprintln!("crikey: appearance retained: {error}"),
        }
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, error: RendererError) {
        if self.terminal_error.is_none() {
            self.terminal_error = Some(error);
        }
        self.shared.lifecycle.fetch_and(!VISIBLE_BIT, Ordering::AcqRel);
        self.shared.clear_all_frames();
        self.exiting = true;
        event_loop.exit();
    }

    fn take_frame(&self, session: u64, acknowledge_wake: bool) -> Option<ViewModel> {
        let mut mailbox = lock_recover(&self.shared.frames);
        if acknowledge_wake && mailbox.wake_session == Some(session) {
            mailbox.wake_session = None;
        }
        match mailbox.latest.as_ref() {
            Some(pending) if pending.session == session => mailbox.latest.take().map(|pending| pending.model),
            _ => None,
        }
    }

    fn accept_latest_frame(&mut self, session: u64, acknowledge_wake: bool) -> bool {
        let Some(frame) = self.take_frame(session, acknowledge_wake) else {
            return false;
        };
        if let Some(graphics) = self.graphics.as_mut() {
            standard_render::retire_pointer_gesture(&graphics.egui_context, &frame, false);
            if retire_replaced_inline_input(
                self.frame
                    .as_ref()
                    .and_then(|frame| frame.navigation.inline_arguments.as_ref()),
                frame.navigation.inline_arguments.as_ref(),
                graphics.egui_state.egui_input_mut(),
            ) {
                clear_action_input(&graphics.egui_context);
            }
            prepare_navigation_focus(&graphics.egui_context, &frame);
            graphics
                .typed_editor
                .retire_unless(frame.navigation.inline_arguments.as_ref());
        }
        self.frame = Some(frame);
        let surface_id = self.web_surface_id();
        if self.ime.set_surface(surface_id) {
            // Composition and pointer ownership cannot survive document
            // replacement, or an Escape that closes the page. Reset the
            // platform IME too; the next layout enables the new owner's IME.
            self.web_pointer.set_surface(surface_id);
            if let Some(graphics) = self.graphics.as_mut() {
                graphics.window.set_ime_allowed(false);
                graphics.egui_state.set_allow_ime(false);
                clear_web_page_geometry(&graphics.egui_context);
            }
        }
        true
    }

    fn request_redraw(&self) {
        if let Some(graphics) = &self.graphics {
            graphics.window.request_redraw();
        }
    }

    fn show(&mut self) {
        if let Some(graphics) = &self.graphics {
            graphics.show();
        }
    }

    fn hide(&mut self) {
        if let Some(graphics) = &mut self.graphics {
            graphics.hide();
        }
        self.frame = None;
        self.pending_activation = None;
        // Hiding disables the input method, so a half-built character does not
        // survive into the next activation.
        self.ime = NativeImeState::default();
        self.cursor_position = None;
        self.web_pointer.set_surface(None);
        // Unmapping the window makes the compositor hand the keyboard back to
        // whatever had it before, so a `Focused(false)` follows every hide.
        // Forgetting the focus here is what stops that event from being read as
        // a fresh click-away and dismissing the *next* activation.
        self.focused = false;
        self.next_repaint = None;
        self.consecutive_surface_retries = 0;
    }

    fn flush_inline_input(&mut self, event_loop: &ActiveEventLoop) {
        if self
            .frame
            .as_ref()
            .is_some_and(|frame| frame.navigation.inline_arguments.is_some())
            && self
                .graphics
                .as_mut()
                .is_some_and(|graphics| !graphics.egui_state.egui_input_mut().events.is_empty())
        {
            self.redraw(event_loop);
        }
    }

    fn dispatch_command(&mut self, event_loop: &ActiveEventLoop, command: UiCommand) {
        let Some(session) = self.active_session else {
            return;
        };
        if matches!(&command, UiCommand::Quit) {
            if let Some(graphics) = self.graphics.as_mut() {
                retire_settings_input(&graphics.egui_context, graphics.egui_state.egui_input_mut());
            }
        }
        if matches!(
            &command,
            UiCommand::Dismiss
                | UiCommand::Cancel
                | UiCommand::Back
                | UiCommand::OpenSettings
                | UiCommand::SetScope(_)
        ) {
            self.flush_inline_input(event_loop);
        }
        (self.on_event)(NativeLauncherEvent::Command { session, command });
        if self.accept_latest_frame(session, false) {
            self.request_redraw();
        }
        if self.frame.as_ref().is_none_or(|frame| !frame.settings_open) {
            if let Some(graphics) = self.graphics.as_mut() {
                retire_settings_input(&graphics.egui_context, graphics.egui_state.egui_input_mut());
            }
        }
        event_loop.set_control_flow(ControlFlow::Wait);
    }

    fn schedule_repaint(&mut self, delay: Duration) {
        if self.active_session.is_none() || delay == Duration::MAX {
            return;
        }
        if delay.is_zero() {
            self.request_redraw();
            return;
        }
        let Some(deadline) = Instant::now().checked_add(delay) else {
            return;
        };
        if self.next_repaint.is_none_or(|scheduled| deadline < scheduled) {
            self.next_repaint = Some(deadline);
        }
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        if self.active_session.is_none() {
            return;
        }
        let Some(model) = self.frame.as_ref() else {
            return;
        };
        let Some(graphics) = self.graphics.as_mut() else {
            return;
        };

        self.next_repaint = None;
        let draw = match graphics.draw(model) {
            Ok(draw) => draw,
            Err(error) => {
                self.fail(event_loop, error);
                return;
            }
        };

        if let Some(presented_at) = draw.presented_at {
            if let Some(requested_at) = self.pending_activation.take() {
                let elapsed = presented_at.saturating_duration_since(requested_at);
                lock_recover(&self.shared.latency).observe(elapsed);
            }
        }
        if draw.retry {
            self.consecutive_surface_retries = self.consecutive_surface_retries.saturating_add(1);
            if self.consecutive_surface_retries >= MAX_CONSECUTIVE_SURFACE_RETRIES {
                self.fail(
                    event_loop,
                    RendererError::Driver("GPU surface recovery did not converge".to_owned()),
                );
                return;
            }
            self.schedule_repaint(SURFACE_RETRY_DELAY);
        } else {
            self.consecutive_surface_retries = 0;
            self.schedule_repaint(draw.repaint_after);
        }
        for command in draw.commands {
            self.dispatch_command(event_loop, command);
        }
        for submission in draw.typed_submissions {
            if let Some(session) = self.active_session {
                (self.on_event)(NativeLauncherEvent::TypedInput { session, submission });
            }
        }
    }

    fn web_surface_id(&self) -> Option<u64> {
        let page = self.frame.as_ref()?.page.as_ref()?;
        page.frame.web.as_ref()?;
        page.web_surface_id.filter(|surface_id| *surface_id != 0)
    }

    fn input_timestamp_ms(&self) -> u64 {
        self.input_started
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    fn web_page_rect(&self, surface_id: u64) -> Option<egui::Rect> {
        let geometry = web_page_geometry(&self.graphics.as_ref()?.egui_context)?;
        (geometry.surface_id == Some(surface_id)).then_some(geometry.rect)
    }

    fn web_pixels_per_point(&self) -> f64 {
        self.graphics
            .as_ref()
            .map_or(1.0, |graphics| {
                graphics.window.scale_factor() * f64::from(graphics.egui_context.zoom_factor())
            })
            .max(f64::MIN_POSITIVE)
    }

    fn web_touch_commands(&mut self, event: &WindowEvent) -> [Option<UiCommand>; 2] {
        let WindowEvent::Touch(touch) = event else {
            return [None, None];
        };
        let surface_id = self.web_surface_id();
        self.web_pointer.set_surface(surface_id);
        let Some(rect) = surface_id.and_then(|surface_id| self.web_page_rect(surface_id)) else {
            return [None, None];
        };
        let scale = self.web_pixels_per_point();
        let timestamp_ms = self.input_timestamp_ms();
        self.web_pointer
            .native_touch_input(
                rect,
                touch,
                scale,
                timestamp_ms,
                native_web_modifiers(self.modifiers),
            )
            .map(|input| input.map(UiCommand::WebInput))
    }

    /// Translates a native event and reports whether the web document owns it.
    /// Position tracking still reaches egui for launcher chrome, without
    /// replaying document input. A drag retains motion and release outside.
    fn web_command(&mut self, event: &WindowEvent) -> (Option<UiCommand>, bool) {
        if let WindowEvent::CursorMoved { position, .. } = event {
            self.cursor_position = Some(*position);
        }
        if matches!(event, WindowEvent::CursorLeft { .. }) {
            self.cursor_position = None;
        }
        let surface_id = self.web_surface_id();
        self.web_pointer.set_surface(surface_id);

        if self.web_pointer.touch_id.is_some()
            && matches!(
                event,
                WindowEvent::CursorMoved { .. }
                    | WindowEvent::CursorLeft { .. }
                    | WindowEvent::MouseInput { .. }
                    | WindowEvent::MouseWheel { .. }
            )
        {
            // A contact owns the emulated pointer until end/cancel. Physical
            // mouse events cannot move it or release its primary button.
            return (None, true);
        }
        let Some(surface_id) = surface_id else {
            return (None, false);
        };
        if matches!(
            event,
            WindowEvent::CursorMoved { .. } | WindowEvent::MouseInput { .. } | WindowEvent::MouseWheel { .. }
        ) {
            let scale = self.web_pixels_per_point();
            self.web_pointer.position = self
                .cursor_position
                .map(|position| web_logical_position(position, scale));
            if self.cursor_position.is_some() {
                // Touch end/cancel clears document hover, not the physical
                // mouse's retained location. A stationary mouse can resume
                // clicking without requiring a CursorMoved first.
                self.web_pointer.departed = false;
            }
        }
        let timestamp_ms = self.input_timestamp_ms();
        match event {
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                if matches!(event.logical_key.as_ref(), Key::Named(NamedKey::Escape)) {
                    let command = (event.state == ElementState::Pressed).then_some(UiCommand::ClosePage);
                    return (command, true);
                }
                (
                    Some(UiCommand::WebInput(web_key_input(
                        surface_id,
                        timestamp_ms,
                        event,
                        self.modifiers,
                    ))),
                    true,
                )
            }
            WindowEvent::KeyboardInput { .. } => (None, true),
            WindowEvent::CursorMoved { .. } => {
                let Some(rect) = self.web_page_rect(surface_id) else {
                    return (None, false);
                };
                let Some((x, y)) = self.web_pointer.motion(rect) else {
                    return (None, false);
                };
                (
                    Some(UiCommand::WebInput(WebSurfaceInput::PointerMove {
                        surface_id,
                        timestamp_ms,
                        x,
                        y,
                        modifiers: native_web_modifiers(self.modifiers),
                    })),
                    self.web_pointer.captured()
                        || self
                            .web_pointer
                            .position
                            .is_some_and(|position| rect.contains(position)),
                )
            }
            WindowEvent::CursorLeft { .. } => (
                self.web_pointer.departure().map(|(x, y)| {
                    UiCommand::WebInput(WebSurfaceInput::PointerMove {
                        surface_id,
                        timestamp_ms,
                        x,
                        y,
                        modifiers: native_web_modifiers(self.modifiers),
                    })
                }),
                true,
            ),
            WindowEvent::MouseInput { state, button, .. } => {
                let button = native_web_button(*button);
                let pressed = *state == ElementState::Pressed;
                let Some((x, y)) = self
                    .web_page_rect(surface_id)
                    .and_then(|rect| self.web_pointer.button(rect, button, pressed))
                else {
                    return (None, false);
                };
                (
                    Some(UiCommand::WebInput(WebSurfaceInput::PointerButton {
                        surface_id,
                        timestamp_ms,
                        x,
                        y,
                        button,
                        pressed,
                        press_count: 1,
                        modifiers: native_web_modifiers(self.modifiers),
                    })),
                    true,
                )
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                let Some((x, y)) = self
                    .web_page_rect(surface_id)
                    .and_then(|rect| self.web_pointer.scroll_position(rect, *phase))
                else {
                    return (None, false);
                };
                let (delta_x, delta_y, precise) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (*x, *y, false),
                    MouseScrollDelta::PixelDelta(delta) => {
                        let delta = web_logical_position(*delta, self.web_pixels_per_point());
                        (delta.x, delta.y, true)
                    }
                };
                (
                    Some(UiCommand::WebInput(WebSurfaceInput::Scroll {
                        surface_id,
                        timestamp_ms,
                        x,
                        y,
                        delta_x,
                        delta_y,
                        precise,
                        modifiers: native_web_modifiers(self.modifiers),
                        stop: matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled),
                    })),
                    true,
                )
            }
            WindowEvent::Ime(Ime::Preedit(text, cursor)) => (
                Some(UiCommand::WebIme(WebImeEvent::Preedit {
                    surface_id,
                    text: text.clone(),
                    cursor: cursor.map(|(begin, end)| {
                        (
                            byte_offset_to_char_index(text, begin),
                            byte_offset_to_char_index(text, end),
                        )
                    }),
                })),
                true,
            ),
            WindowEvent::Ime(Ime::Commit(text)) => (
                Some(UiCommand::WebIme(WebImeEvent::Commit {
                    surface_id,
                    text: text.clone(),
                })),
                true,
            ),
            WindowEvent::Ime(Ime::Disabled) => (
                Some(UiCommand::WebIme(WebImeEvent::Preedit {
                    surface_id,
                    text: String::new(),
                    cursor: None,
                })),
                true,
            ),
            WindowEvent::Ime(Ime::Enabled) => (None, true),
            _ => (None, false),
        }
    }
}

impl<F> ApplicationHandler<NativeEvent> for NativeApplication<F>
where
    F: FnMut(NativeLauncherEvent),
{
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::Wait);
        if self.graphics.is_some() {
            if self.active_session.is_some() {
                self.show();
            }
            return;
        }

        match GraphicsState::new(event_loop, &self.config, self.proxy.clone()) {
            Ok(graphics) => {
                graphics
                    .egui_context
                    .data_mut(|data| data.insert_temp(navigation_id(), Arc::clone(&self.navigation)));
                self.graphics = Some(graphics);
                self.update_appearance(
                    *self.appearance.preferences(),
                    observed_system_theme(
                        self.graphics
                            .as_ref()
                            .and_then(|graphics| graphics.window.theme()),
                    ),
                );
                self.graphics_ready_at = Some(Instant::now());
                if self.active_session.is_some() {
                    self.show();
                }
            }
            Err(error) => self.fail(event_loop, error),
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: NativeEvent) {
        if matches!(
            &event,
            NativeEvent::Activate { .. }
                | NativeEvent::Toggle { .. }
                | NativeEvent::Hide { .. }
                | NativeEvent::ProviderAnswer { .. }
                | NativeEvent::ActionCompletion
        ) {
            self.flush_inline_input(event_loop);
        }
        match event {
            NativeEvent::Navigation(navigation) => {
                if let Some(graphics) = &mut self.graphics {
                    apply_native_navigation(
                        &graphics.egui_context,
                        graphics.egui_state.egui_input_mut(),
                        &navigation,
                    );
                }
                self.navigation = navigation;
                self.request_redraw();
            }
            NativeEvent::Appearance(preferences) => {
                self.update_appearance(preferences, self.appearance.system_theme());
            }
            NativeEvent::Activate {
                session,
                requested_at,
            } => {
                if !self.shared.is_visible_session(session) {
                    return;
                }
                if self.active_session != Some(session) {
                    self.active_session = Some(session);
                    self.frame = None;
                    self.pending_activation = self
                        .graphics_ready_at
                        .filter(|ready_at| requested_at >= *ready_at)
                        .map(|_| requested_at);
                    self.next_repaint = None;
                    (self.on_event)(NativeLauncherEvent::Activated);
                }
                self.accept_latest_frame(session, false);
                self.show();
                self.request_redraw();
            }
            NativeEvent::Toggle { session } => {
                if self.active_session != Some(session) || self.shared.session() != session {
                    return;
                }
                (self.on_event)(NativeLauncherEvent::Command {
                    session,
                    command: UiCommand::Dismiss,
                });
                self.shared.clear_frames(session);
                self.active_session = None;
                self.hide();
            }
            NativeEvent::Hide { session } => {
                if self.active_session == Some(session) {
                    self.active_session = None;
                    self.hide();
                }
            }
            NativeEvent::FrameReady { session } => {
                if self.active_session == Some(session) {
                    if self.accept_latest_frame(session, true) {
                        self.request_redraw();
                    }
                } else {
                    // The frame belongs to a session this thread has not
                    // activated yet (a submission can overtake its own
                    // `Activate`) or to one it has already left. Either way the
                    // wake this event carried is spent and must be retired, or
                    // the next submission for that session never wakes the
                    // loop and the list stops updating.
                    self.shared.acknowledge_wake(session);
                }
            }
            NativeEvent::ProviderAnswer { session } => {
                // Retired first, whatever happens next: the merge the host is
                // about to perform is exactly when the next answer can land,
                // and a promise still outstanding then would lose its wake.
                self.shared.acknowledge_answer_wake(session);
                // Nothing about the window changes here. An answer for a
                // session this thread has already left is simply dropped: the
                // rows it would merge into are gone, and merging it into
                // whatever came after would be the older query's answer under
                // the newer query's generation.
                if self.active_session == Some(session) {
                    (self.on_event)(NativeLauncherEvent::ProviderAnswer);
                }
            }
            NativeEvent::ActionCompletion => {
                // Retire first: a producer completing during the host drain
                // must be able to announce another turn, even without a view.
                self.shared.acknowledge_action_wake();
                (self.on_event)(NativeLauncherEvent::ActionCompletion);
            }
            NativeEvent::RepaintAfter(delay) => self.schedule_repaint(delay),
            NativeEvent::DriverError(message) => {
                self.fail(event_loop, RendererError::Driver(message));
            }
            NativeEvent::Exit => {
                self.exiting = true;
                self.active_session = None;
                // Cleared here rather than only in `request_exit`, so that the
                // event means the same thing whoever sends it: the Windows
                // session-end subclass sends it from a window procedure that
                // holds no handle.
                self.shared.lifecycle.fetch_and(!VISIBLE_BIT, Ordering::AcqRel);
                self.shared.clear_all_frames();
                self.hide();
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        if self
            .graphics
            .as_ref()
            .is_none_or(|graphics| graphics.window.id() != window_id)
        {
            return;
        }
        #[cfg(target_os = "linux")]
        if matches!(&event, WindowEvent::Focused(false)) && self.x11_retains_input_focus() {
            // winit also reports XI_FocusOut for passive Grab/Ungrab. Those
            // notifications do not transfer X input focus: do not clear egui,
            // cancel recording, or dismiss before the queued global receipt.
            return;
        }
        if matches!(&event, WindowEvent::Focused(false) | WindowEvent::CloseRequested) {
            self.flush_inline_input(event_loop);
        }

        // Touch must cross the same immediate ownership boundary as native
        // keys and mouse input. Deferring it until redraw reorders a tap before
        // a key and can retarget queued contacts to a replacement document.

        let touch_commands = if self.active_session.is_some() {
            self.web_touch_commands(&event)
        } else {
            [None, None]
        };
        let (mut command, web_consumed) = if self.active_session.is_some() {
            self.web_command(&event)
        } else {
            (None, false)
        };
        if command.is_none() && !web_consumed {
            command = match &event {
                WindowEvent::KeyboardInput {
                    event,
                    is_synthetic: false,
                    ..
                } => self.host_key_command(event),
                _ => None,
            };
        }
        if command.is_some()
            && !web_consumed
            && self.frame.as_ref().is_some_and(|frame| frame.page.is_none())
            && self
                .graphics
                .as_mut()
                .is_some_and(|graphics| !graphics.egui_state.egui_input_mut().events.is_empty())
        {
            // Only a real semantic command is an ordering boundary. Ordinary
            // typing remains coalesced; queued text precedes command execution.
            self.redraw(event_loop);
            command = match &event {
                WindowEvent::KeyboardInput {
                    event,
                    is_synthetic: false,
                    ..
                } => self.host_key_command(event),
                _ => command,
            };
        }
        // Linux does not forward preedit to egui. Fence composition-owned
        // launcher transient-control keys here, at their actual native event position, rather than
        // overwriting the renderer's batch-start state with the final IME state.
        let ime_owned_action_key = self.ime.composing
            && !web_consumed
            && matches!(&event, WindowEvent::KeyboardInput { event, .. } if {
                matches!(event.logical_key.as_ref(), Key::Named(NamedKey::Enter | NamedKey::Escape))
                    || self.frame.as_ref().is_some_and(|model| {
                        native_navigation_key(event.logical_key.as_ref()).and_then(|key| navigation_chord(&self.navigation, key, crikey_platform::Modifiers {
                            ctrl: self.modifiers.control_key(), alt: self.modifiers.alt_key(), shift: self.modifiers.shift_key(), meta: self.modifiers.super_key(),
                        })).is_some_and(|chord| self.navigation.resolve(chord, navigation_context(model, crate::navigation::NavigationOwner::Query, false)).is_some())
                    })
            });
        {
            let Some(graphics) = self.graphics.as_mut() else {
                return;
            };
            if matches!(&event, WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed)
            {
                command = prepare_native_key_command(&graphics.egui_context, command);
            }
            let pointer_position_changed = matches!(
                &event,
                WindowEvent::CursorMoved { .. } | WindowEvent::CursorLeft { .. }
            );
            if (command.is_none() && !web_consumed && !ime_owned_action_key) || pointer_position_changed {
                let start = graphics.egui_state.egui_input_mut().events.len();
                let response = graphics
                    .egui_state
                    .on_window_event(graphics.window.as_ref(), &event);
                if matches!(&event, WindowEvent::KeyboardInput { .. }) {
                    let events = &graphics.egui_state.egui_input_mut().events;
                    graphics.egui_context.data_mut(|data| {
                        let native = data
                            .get_temp_mut_or_default::<NativeNavigationInput>(native_navigation_input_id());
                        native.record(events, start, self.modifiers);
                        native.bind_navigation(events, start, &self.navigation);
                    });
                }
                // RedrawRequested is serviced below, not another redraw request.
                if response.repaint
                    && !matches!(&event, WindowEvent::RedrawRequested)
                    && self.active_session.is_some()
                {
                    graphics.window.request_redraw();
                }
            }
            // `egui-winit` discards every `WindowEvent::Ime` when it is built
            // for Linux (egui #5008), where an input method that echoes plain
            // keys would otherwise insert their text twice. That reasoning
            // does not cover a character an X input method *composed*: winit
            // emits either a `KeyboardInput` or an `Ime::Commit` for one key
            // event and never both (`x11/event_processor.rs`, the
            // `keycode != 0 && !is_composing` branch returns before the commit
            // path), and the press that finishes a compose sequence is
            // filtered, so the commit is the only delivery of those bytes.
            // Dropping it loses the character outright.
            //
            // The `Enabled` that precedes it is not decoration. egui only
            // accepts a commit whose caret still sits where the composition
            // was anchored (`text_edit/builder.rs`, `ImeEvent::Commit`), and
            // the X11 stream carries no `Ime::Enabled` before a commit -- only
            // `Ime::Preedit("", None)`, which is a preedit *clear*, not an
            // anchor. Anchoring here means the composed text replaces the
            // selection and lands at the caret.
            //
            // Preedit is deliberately not forwarded: egui expects the
            // Windows/macOS ordering, in which the anchor precedes the
            // composition, and replaying X11's `Preedit("", None)` before a
            // commit moves the caret off that anchor and drops the character.
            // A Linux composition is therefore invisible until it commits,
            // which is a display limitation, not a lost keystroke.
            #[cfg(target_os = "linux")]
            if !web_consumed {
                if let WindowEvent::Ime(Ime::Commit(text)) = &event {
                    let events = &mut graphics.egui_state.egui_input_mut().events;
                    events.push(egui::Event::Ime(egui::ImeEvent::Enabled));
                    events.push(egui::Event::Ime(egui::ImeEvent::Commit(text.clone())));
                }
            }
            match &event {
                WindowEvent::Resized(size) => graphics.resize(size.width, size.height),
                WindowEvent::ScaleFactorChanged { .. } => {
                    let size = graphics.window.inner_size();
                    graphics.resize(size.width, size.height);
                }
                _ => {}
            }
        }

        // Enter commits a composition and Escape abandons one, so while an
        // input method owns the keyboard those keys must not also run a result
        // or close the launcher. Record this event before dispatch: the host
        // callback may close or replace its document, whose composition reset
        // must not be overwritten by the retired owner's preedit afterwards.
        if let WindowEvent::Ime(ime) = &event {
            self.ime.update(ime);
        }

        for command in touch_commands.into_iter().flatten() {
            self.dispatch_command(event_loop, command);
        }

        if let Some(command) = command {
            collection_navigation_after_command(
                self.graphics.as_ref().map(|graphics| &graphics.egui_context),
                self.frame.as_ref(),
                &command,
            );

            self.dispatch_command(event_loop, command);
        } else if matches!(
            &event,
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            } | WindowEvent::Touch(Touch {
                phase: TouchPhase::Started,
                ..
            })
        ) {
            // The press precedes egui's double-click recognition on release.
            self.dispatch_command(event_loop, UiCommand::PointerActivity);
        } else if matches!(
            &event,
            WindowEvent::KeyboardInput {
                event: KeyEvent {
                    state: ElementState::Pressed,
                    ..
                },
                ..
            } | WindowEvent::Ime(Ime::Commit(_))
        ) {
            // Editor/document-owned input does not execute a host shortcut, but
            // it still retires older deliberate page-presentation intent.
            self.dispatch_command(event_loop, UiCommand::UserActivity);
        }

        match event {
            WindowEvent::ThemeChanged(theme) => {
                self.update_appearance(*self.appearance.preferences(), observed_system_theme(Some(theme)))
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::KeyboardInput { .. }
            | WindowEvent::CursorMoved { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. } => {}
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            WindowEvent::CloseRequested => self.dispatch_command(event_loop, UiCommand::Dismiss),
            // A launcher is dismissed by being clicked away from, the way
            // Spotlight and Alfred are. The dismissal is the same one Escape
            // ends at, so it goes through `dispatch_command` and lets the host
            // clear the view model and hide the window; hiding here as well
            // would be a second, divergent path.
            WindowEvent::Focused(focused) => {
                if !focused {
                    if let Some(graphics) = &self.graphics {
                        clear_action_input(&graphics.egui_context);
                    }
                    self.dispatch_command(event_loop, UiCommand::CancelShortcutCapture);
                }
                let dismiss =
                    should_dismiss_on_focus_change(focused, self.active_session.is_some(), self.focused);
                let web_surface_id = self.web_surface_id();
                self.focused = focused;
                if let Some(surface_id) = web_surface_id {
                    self.dispatch_command(
                        event_loop,
                        UiCommand::WebInput(WebSurfaceInput::Focus { surface_id, focused }),
                    );
                }
                if dismiss {
                    self.dispatch_command(event_loop, UiCommand::Dismiss);
                }
            }
            WindowEvent::Destroyed if !self.exiting => {
                self.fail(event_loop, RendererError::WindowDestroyed);
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.active_session.is_none() {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        match self.next_repaint {
            Some(deadline) if deadline <= Instant::now() => {
                self.next_repaint = None;
                self.request_redraw();
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

struct GraphicsState {
    window: Arc<Window>,
    /// Whether the canvas itself is drawn see-through, which is a theme
    /// decision carried from [`NativeLauncherConfig`].
    transparent: bool,
    /// Whether the surface can present the pixels outside the launcher's
    /// rounded silhouette as nothing at all.
    ///
    /// Separate from `transparent`, because they answer different questions: a
    /// launcher with an opaque canvas still needs its corners left unpainted,
    /// and only this says whether the surface can do that.
    shaped: bool,
    /// Whether the window was created able to carry alpha at all, which is
    /// what separates a desktop that will not composite from a graphics stack
    /// that will not blend. The two are fixed in different places, so the
    /// launcher has to be able to say which one it hit.
    alpha_surface: bool,
    /// The rounding preference last applied to the window, or `None` before
    /// any frame has said what it should be.
    ///
    /// Kept so the window manager is asked only when the answer changes: the
    /// preference outlives the frame that set it, and re-asking on every frame
    /// would be a syscall per repaint for a value that changes when a user
    /// opens settings and almost never otherwise.
    rounded: Option<bool>,
    /// Whether this launcher has already said it cannot round its corners.
    ///
    /// Once per process, not once per frame: the reason cannot change while
    /// the window lives, and a line repeated on every repaint is a line
    /// nobody reads.
    reported_square: bool,
    /// The height the window returns to as soon as it has something to show
    /// below the query field, in logical pixels.
    expanded_height: u32,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_config: wgpu::SurfaceConfiguration,
    renderer: Renderer,
    egui_context: egui::Context,
    egui_state: egui_winit::State,
    typed_editor: crate::typed_input::TypedEditor,
}

/// Whether this frame shows a result list at all.
///
/// Both halves of the launcher's geometry ask this -- the height the window is
/// resized to and the layout drawn inside it -- and they must not answer
/// differently. When they did, a query that matched nothing was sized as the
/// compact window and laid out with a result area anyway, and because
/// `draw_results` floors the list at a minimum height, the footer was pushed
/// onto the bottom edge of a window that had never reserved room for a list.
///
/// Rows are admitted by the view model, including the root command home.
fn shows_results(model: &ViewModel) -> bool {
    !model.rows.is_empty() || model.action_panel.is_some()
}

/// How tall the window has to be to show `model`, in logical pixels.
///
/// The launcher is a query field that grows a list under itself and shrinks
/// back when the list empties. Nothing under the field -- no rows, no settings
/// surface -- is [`theme::COMPACT_WINDOW_HEIGHT`], and that includes a query
/// the providers have not answered yet: a window that grew on the first
/// keystroke would stand there as an empty panel until results arrived.
///
/// With rows, the height is arithmetic over the row metrics rather than a
/// measurement of the frame. egui lays the frame out inside whatever window
/// already exists, so asking it how tall the content is answers with the
/// current window height and the size never changes again. The metrics are
/// pinned instead, by `every_result_row_matches_the_pinned_row_metrics`, which
/// lays real rows out and fails if the drawing and this sum disagree, and by
/// `a_listed_window_leaves_the_status_line_room_to_be_read`, which fails if
/// the sum below stops covering everything the frame actually draws.
fn desired_window_height(model: &ViewModel, expanded_height: u32, metrics: &theme::Metrics) -> u32 {
    // A page and the settings surface are the two full-height surfaces, and
    // both get the whole window: the page's own extent is the plugin's to
    // choose, so there is nothing to compute it from, and a page laid out into
    // the compact window would have almost no room to draw in.
    if model.settings_open
        || model.page.is_some()
        || model.navigation.standard.is_some()
        || model.preview.status.is_some()
        || model.navigation.can_go_back
        || model.navigation.unavailable.is_some()
        || !model.navigation.recall.is_empty()
        || model.navigation.inline_arguments.is_some()
        || !model.navigation.scopes.is_empty()
        || !model.navigation.section_headers.is_empty()
    {
        return expanded_height;
    }
    let diagnostic_rows = model.navigation.interface_diagnostics.iter().flatten().count() as f32;
    let compact_height =
        metrics.compact_window_height + diagnostic_rows * (metrics.control_height + metrics.item_spacing_y);
    if !shows_results(model) {
        return compact_height.ceil() as u32;
    }
    let rows = model.rows.len();
    // The list, plus the gap above it, added to the compact frame -- the field
    // and the footer inside both panel margins -- which
    // [`theme::COMPACT_WINDOW_HEIGHT`] already is. Nothing here re-derives the
    // field or the footer: the last thing a listed frame draws is the status
    // line, and the panel's bottom margin under it is part of the compact
    // height, so a listed window is the compact one with a list inserted.
    //
    // That insertion's gap combines the explicit space
    // [`draw_launcher`] puts above the list plus the item spacing egui adds
    // ahead of it. Leaving the implicit half out of the sum is how the frame
    // used to end lower than the window it was sized for.
    //
    // Saturating throughout: a result set large enough to overflow this is
    // clamped to the expanded height anyway.
    let gaps = (rows.saturating_sub(1) as f32) * metrics.row_gap;
    let list = (rows as f32) * metrics.row_height + gaps + metrics.item_spacing_y + metrics.space_3;
    // The action list opens between the results and the status line, so it
    // needs room of its own. Without this a single result with alternates
    // opened its actions into a window sized for the list alone and pushed the
    // status line off the bottom -- the same clipping, from the other
    // direction, and one that a long result set hides because it is clamped.
    let actions = if model.action_panel.is_some() {
        metrics.item_spacing_y + metrics.space_3 + metrics.scaled(actions_overlay_height())
    } else {
        0.0
    };
    let total = compact_height + list + actions;
    (total.ceil().max(0.0) as u32).clamp(
        compact_height.ceil() as u32,
        expanded_height.max(compact_height.ceil() as u32),
    )
}

/// The physical size the next frame must be built at, given the size the
/// window has now, the height that was just requested of it, and whatever
/// `Window::request_inner_size` answered.
///
/// A backend that resizes synchronously answers `Some` with the size it
/// actually gave, which is not always the size that was asked for -- a
/// minimum size or a tiling constraint can cut it down -- so the granted size
/// wins. A backend that resizes asynchronously (X11, Wayland, and Windows in
/// several situations) answers `None`: the window is about to become the
/// requested height, and the frame has to be built for the window it is
/// becoming rather than the one it is leaving. Building at the old size and
/// presenting into the new window leaves the compositor scaling one frame up
/// -- the single-frame stretch of the query field seen when results arrive --
/// until the `Resized` event lands and a correct frame replaces it.
///
/// Shrinking is susceptible in exactly the same way, with the stretch running
/// the other way: a tall frame squeezed into a short window for one frame when
/// the results are cleared. It is less noticeable but not less wrong, and the
/// requested height is the right answer in both directions.
///
/// When the requested height is the height the window already has, the `None`
/// branch returns that same size, so the caller's `resize` hits its
/// unchanged-size early return and the common frame costs nothing.
fn next_frame_size(
    current: PhysicalSize<u32>,
    target_height: u32,
    granted: Option<PhysicalSize<u32>>,
) -> PhysicalSize<u32> {
    granted.unwrap_or(PhysicalSize::new(current.width, target_height))
}

fn applied_expanded_height(configured: u32, metrics: &theme::Metrics) -> u32 {
    (configured as f32 * metrics.scale).ceil() as u32
}

fn physical_window_height(logical: u32, scale: f64) -> u32 {
    ((f64::from(logical) * scale).round() as u32).max(1)
}

fn window_height_request(
    model: &ViewModel,
    current: PhysicalSize<u32>,
    expanded: u32,
    metrics: &theme::Metrics,
    scale: f64,
) -> PhysicalSize<u32> {
    PhysicalSize::new(
        current.width,
        physical_window_height(
            desired_window_height(model, applied_expanded_height(expanded, metrics), metrics),
            scale,
        ),
    )
}

fn contained_window_position(
    position: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    origin: PhysicalPosition<i32>,
    screen: PhysicalSize<u32>,
) -> PhysicalPosition<i32> {
    let clamp = |value: i32, start: i32, extent: u32, available: u32| {
        let end = i64::from(start) + i64::from(available.saturating_sub(extent));
        i64::from(value).clamp(i64::from(start), end) as i32
    };
    PhysicalPosition::new(
        clamp(position.x, origin.x, size.width, screen.width),
        clamp(position.y, origin.y, size.height, screen.height),
    )
}

fn centred_origin(screen: PhysicalSize<u32>, window_width: u32, expanded_height_physical: u32) -> (u32, u32) {
    // Saturating on both axes, because a window larger than the monitor must
    // land at the edge rather than wrap around to an enormous coordinate.
    let x = screen.width.saturating_sub(window_width) / 2;
    let y = screen.height.saturating_sub(expanded_height_physical) / 2;
    (x, y)
}

/// Device limits for a renderer whose swapchain follows the physical window.
///
/// The downlevel baseline keeps the shaders portable, but its 2D texture limit
/// is only 2048 pixels. A normal high-DPI window can exceed that before the
/// launcher draws its first frame, and wgpu validates the surface extent
/// against the limits requested for the device. Resolution limits therefore
/// come from the compatible adapter; all unrelated limits stay downlevel.
fn required_device_limits(adapter_limits: wgpu::Limits) -> wgpu::Limits {
    wgpu::Limits::downlevel_defaults().using_resolution(adapter_limits)
}

/// Picks the surface compositing mode that matches the shape the window is
/// allowed to have.
///
/// The launcher is a rounded rectangle on an undecorated window, so its
/// corners are *outside* what it paints, and it needs a surface that carries
/// alpha to leave them unpainted. That is only worth asking for where the
/// desktop composites: on a session that does not, the channel is discarded
/// downstream and the corners present as solid black, so `composited` false
/// asks for an opaque surface and the launcher keeps its square window.
///
/// egui produces premultiplied colours, so
/// [`CompositeAlphaMode::PreMultiplied`] is the match for a shaped window and
/// `PostMultiplied` its fallback. Those two, and nothing else: they are the
/// only modes that *state* the surface blends. `Inherit` is deliberately not
/// ranked, even though it is the one non-opaque mode Mesa's X11 surfaces
/// advertise and taking it would round the window on many of them —
/// `VkCompositeAlphaFlagBitsKHR` defines it as the alpha behaviour being
/// unknown to Vulkan and settable only through native window-system calls, so
/// a surface offering it has promised nothing. Choosing it and leaving the
/// corners unpainted is how they come back as black notches on the platforms
/// where the guess is wrong. An X11 session with no compositing manager keeps
/// its square window rather than falling back to a clip: the `SHAPE`
/// extension could cut the corners out without any promise about alpha, and
/// [`crate::window_shape`] records why that shipped in 0.1.14 and was
/// removed.
///
/// `Auto` is the shared fallback, and the first advertised mode is the last
/// resort so a backend offering none of them still starts. A shaped window
/// that ends up opaque anyway is handled where the shape is drawn, not here.
fn preferred_alpha_mode(
    modes: &[wgpu::CompositeAlphaMode],
    composited: bool,
) -> Option<wgpu::CompositeAlphaMode> {
    let ranked: &[wgpu::CompositeAlphaMode] = if composited {
        &[
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::PostMultiplied,
        ]
    } else {
        &[wgpu::CompositeAlphaMode::Opaque, wgpu::CompositeAlphaMode::Auto]
    };
    for preferred in ranked {
        if modes.contains(preferred) {
            return Some(*preferred);
        }
    }
    if modes.contains(&wgpu::CompositeAlphaMode::Auto) {
        return Some(wgpu::CompositeAlphaMode::Auto);
    }
    modes.first().copied()
}

/// Why a launcher that was asked for rounded corners has square ones.
///
/// Called only once both routes to a shape are gone -- the surface would not
/// blend a drawn one and no window manager would round the window -- so this
/// names the half that was reachable and failed rather than deciding anything.
/// A desktop that will not composite and a graphics stack that will not blend
/// are fixed in different places, and the corner looks identical from the
/// outside.
///
/// `alpha_surface` is whether the window was created able to carry alpha at
/// all. Windows never is, and is never missing a compositor for it: its route
/// is the corner preference, and only a release too old to have one lands
/// here.
fn square_corner_reason(alpha_surface: bool) -> Option<&'static str> {
    if cfg!(target_os = "windows") {
        return Some("this Windows is too old to round a window, so the launcher's corners are square");
    }
    if alpha_surface {
        return Some("this graphics surface will not blend, so the launcher's corners are square");
    }
    Some("the desktop is not compositing window transparency, so the launcher's corners are square")
}

impl GraphicsState {
    fn new(
        event_loop: &ActiveEventLoop,
        config: &NativeLauncherConfig,
        proxy: Arc<EventProxy>,
    ) -> Result<Self, RendererError> {
        // Two ways to give the window its rounded shape, and a platform uses
        // exactly one. Everywhere but Windows the corners are simply not
        // painted, which needs a surface carrying alpha and a desktop that
        // composites it. Windows has neither available to it -- the Direct3D
        // swapchain attached to an `HWND` presents one composite mode, and it
        // is opaque -- so there the shape is clipped out of the window by
        // [`crate::window_shape`] instead, and asking for a transparent window
        // as well would only turn on a blur nothing can see through.
        let alpha_surface = config.composited && !cfg!(target_os = "windows");
        let attributes = Window::default_attributes()
            .with_title(config.title.clone())
            // The launcher opens on an empty query, which is the compact
            // window. Creating it at the configured height instead would show a
            // tall empty box for the frame it takes to fit itself, and would
            // place the first centring for a height nothing ever displays.
            // `config.height` is what the window expands to, not what it opens
            // at, and it is carried as `expanded_height`.
            .with_inner_size(LogicalSize::new(
                f64::from(config.width),
                f64::from(theme::COMPACT_WINDOW_HEIGHT),
            ))
            .with_min_inner_size(LogicalSize::new(
                f64::from(theme::MIN_WINDOW_WIDTH),
                f64::from(theme::MIN_WINDOW_HEIGHT),
            ))
            .with_resizable(true)
            .with_decorations(false)
            // The corners outside the launcher's shape are left unpainted, and
            // an opaque window has nowhere to put them. Asked for only where
            // the desktop actually composites: an X11 session with no
            // compositing manager discards the alpha and presents those pixels
            // black, so there the launcher stays the rectangle it was.
            .with_transparent(alpha_surface)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_visible(false);
        let window = Arc::new(event_loop.create_window(attributes)?);
        // A hidden launcher is still the process a Windows installer has to
        // replace, and it has to leave when the operating system asks it to.
        // The request cannot travel as a `UiCommand`: `dispatch_command` drops
        // commands that arrive with no active session and an idle launcher has
        // none. `NativeEvent::Exit` is where the settings surface's quit
        // control ends up too, so the host's orderly shutdown -- selection
        // history, plugin children -- is the one that already exists.
        #[cfg(target_os = "windows")]
        {
            let exit_proxy = proxy.clone();
            let _installed = crate::session_end::watch(
                window.as_ref(),
                Box::new(move || {
                    let _ = exit_proxy.send(NativeEvent::Exit);
                }),
            );
        }
        pollster::block_on(Self::initialize(
            window,
            proxy,
            config.transparent,
            alpha_surface,
            config.height,
            config.present_mode,
        ))
    }

    async fn initialize(
        window: Arc<Window>,
        proxy: Arc<EventProxy>,
        transparent: bool,
        // Whether this window was created able to carry alpha, which is
        // `NativeLauncherConfig::composited` resolved against how the platform
        // shapes a window at all.
        alpha_surface: bool,
        expanded_height: u32,
        present_mode: wgpu::PresentMode,
    ) -> Result<Self, RendererError> {
        let instance = wgpu::Instance::default();
        let surface = instance.create_surface(Arc::clone(&window))?;
        let preferred = wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        };
        let adapter = match instance.request_adapter(&preferred).await {
            Some(adapter) => adapter,
            None => instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    force_fallback_adapter: true,
                    ..preferred
                })
                .await
                .ok_or(RendererError::NoCompatibleAdapter)?,
        };
        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("crikey launcher device"),
                    required_features: wgpu::Features::empty(),
                    required_limits: required_device_limits(adapter.limits()),
                    memory_hints: wgpu::MemoryHints::MemoryUsage,
                },
                None,
            )
            .await?;

        let error_proxy = proxy.clone();
        device.on_uncaptured_error(Box::new(move |error| {
            let _ = error_proxy.send(NativeEvent::DriverError(error.to_string()));
        }));

        let capabilities = surface.get_capabilities(&adapter);
        let format = egui_wgpu::preferred_framebuffer_format(&capabilities.formats)
            .map_err(|_| RendererError::NoSurfaceFormat)?;
        let alpha_mode = preferred_alpha_mode(&capabilities.alpha_modes, alpha_surface)
            .ok_or(RendererError::NoSurfaceAlphaMode)?;
        // Two independent ways to lose alpha, and the shape needs both to hold:
        // the desktop has to composite the window, and the surface has to
        // advertise a mode that carries the channel. Either one missing and
        // anything left unpainted would present as solid black instead of
        // disappearing, so both give way together -- the window is cleared to
        // the canvas colour, which squares the corners off honestly, and a
        // translucent canvas is drawn opaque.
        let shaped = alpha_surface && alpha_mode != wgpu::CompositeAlphaMode::Opaque;
        let transparent = transparent && shaped;
        let size = window.inner_size();
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            desired_maximum_frame_latency: 1,
            present_mode,
            alpha_mode,
            view_formats: Vec::new(),
        };
        surface.configure(&device, &surface_config);
        // Nothing is asked of the window here. Whether it should be rounded is
        // a preference that arrives on the frame, and it can change while the
        // launcher runs, so it is applied where the frames are -- see
        // `apply_window_rounding`.

        let egui_context = create_launcher_context();
        let repaint_proxy = proxy;
        egui_context.set_request_repaint_callback(move |request| {
            if request.viewport_id == egui::ViewportId::ROOT {
                let _ = repaint_proxy.send(NativeEvent::RepaintAfter(request.delay));
            }
        });
        let egui_state = egui_winit::State::new(
            egui_context.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(device.limits().max_texture_dimension_2d as usize),
        );
        let renderer = Renderer::new(&device, format, None, 1, false);
        Ok(Self {
            typed_editor: crate::typed_input::TypedEditor::default(),
            window,
            transparent,
            shaped,
            alpha_surface,
            rounded: None,
            reported_square: false,
            expanded_height,
            surface,
            device,
            queue,
            surface_config,
            renderer,
            egui_context,
            egui_state,
        })
    }

    /// Positions the window so that the *expanded* launcher is centred on the
    /// monitor the user is working on.
    ///
    /// Centring happens on every show rather than once at creation: the window
    /// is summoned by a global hotkey, and between two summons the user may
    /// have moved to another monitor, changed the resolution, or docked the
    /// machine. A launcher that reappears on the display they left is a
    /// launcher they have to go looking for.
    ///
    /// The vertical origin is derived from `expanded_height` rather than from
    /// the compact height or from whatever height the window happens to be
    /// right now. The window only ever grows downwards as results arrive, so
    /// anchoring the top edge where the expanded window's top edge belongs
    /// leaves the whole surface balanced on screen for the state it spends its
    /// working life in -- showing results. The price is that the empty box sits
    /// above the middle of the screen while there is nothing to show, which the
    /// owner prefers to a full list hanging off the bottom half.
    ///
    /// Using the current height instead would be worse on both counts: it would
    /// move the query field for every result count, and the height at the
    /// moment of showing is last session's, not the one the first frame is
    /// about to ask for.
    fn center_on_active_monitor(&self) {
        // The monitor the window is on, falling back to the primary.
        // `current_monitor` answers for a hidden window too, which is the state
        // this is called in.
        let Some(monitor) = self
            .window
            .current_monitor()
            .or_else(|| self.window.primary_monitor())
        else {
            // A backend that will not name a monitor cannot be asked where the
            // middle is; leaving the window where it is beats guessing at 0,0.
            return;
        };
        let screen = monitor.size();
        if screen.width == 0 || screen.height == 0 {
            return;
        }
        let scale = self.window.scale_factor();
        let appearance = resolved_appearance(&self.egui_context);
        let expanded = physical_window_height(
            applied_expanded_height(self.expanded_height, &appearance.palette.metrics),
            scale,
        );
        let width = self.window.outer_size().width;
        // No short-screen clamp is needed any more. The origin is already
        // derived from the expanded height, so `y + expanded` is at most
        // `screen.height` whenever the expanded window fits, and the saturating
        // subtraction pins `y` to 0 when it does not -- which is the lowest the
        // old clamp could ever have pushed it anyway.
        let (x, y) = centred_origin(screen, width, expanded);
        let origin = monitor.position();
        self.window.set_outer_position(PhysicalPosition::new(
            origin.x + i32::try_from(x).unwrap_or(0),
            origin.y + i32::try_from(y).unwrap_or(0),
        ));
    }

    fn show(&self) {
        // Before the window is mapped: a position set afterwards is a visible
        // jump from wherever the compositor first put it.
        self.center_on_active_monitor();
        self.window.set_visible(true);
        self.window.set_ime_allowed(true);
        self.window.focus_window();
        self.window.request_redraw();
    }

    fn hide(&mut self) {
        self.typed_editor.clear();
        crate::settings_management::clear_editors(&self.egui_context);
        clear_action_input(&self.egui_context);
        let _ = self.egui_state.take_egui_input(&self.window);
        self.window.set_ime_allowed(false);
        self.window.set_visible(false);
        for id in release_launcher_textures(&self.egui_context) {
            self.renderer.free_texture(&id);
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        if self.surface_config.width == width && self.surface_config.height == height {
            return;
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface.configure(&self.device, &self.surface_config);
        // Nothing shape-related belongs here any more. A region had to be
        // rebuilt at every size because it was expressed in window
        // coordinates; a corner preference is a property of the window and
        // survives a resize on its own.
    }

    /// Asks the window manager for the shape this frame wants, when that has
    /// changed since the last one.
    ///
    /// Three ways a launcher ends up with rounded corners and only one of them
    /// is here. Where the surface blends, the shape is drawn into the frame
    /// and this finds nothing to do. Where it does not -- Windows -- the
    /// compositor is asked to round the window itself. Where neither is
    /// available, the window stays square, because the remaining option is a
    /// clip and a clip is whole pixels: it was shipped once, in 0.1.14, and
    /// the stepped arc it left was reported as a rendering fault.
    ///
    /// The refusal is reported once and only when the user asked for the
    /// corners, because a square window looks the same however it got that way
    /// and nobody should be told about a shape they turned off.
    fn apply_window_rounding(&mut self, rounded: bool) {
        if self.rounded == Some(rounded) {
            return;
        }
        self.rounded = Some(rounded);
        let by_window_manager = crate::window_shape::round(&self.window, rounded);
        if !rounded || self.shaped || by_window_manager || self.reported_square {
            return;
        }
        if let Some(reason) = square_corner_reason(self.alpha_surface) {
            self.reported_square = true;
            eprintln!("crikey: {reason}");
        }
    }

    /// Resizes the window to the height the next frame needs, and answers with
    /// the physical size that frame must be built at.
    ///
    /// Called before the frame is built, so the surface, the egui layout and
    /// the window all describe the same height. The surface is reconfigured to
    /// that size here on both paths, synchronous and asynchronous, rather than
    /// only when the backend grants the resize outright: see [`next_frame_size`]
    /// for why a frame built at the outgoing size is the one-frame stretch the
    /// launcher used to show whenever results arrived.
    ///
    /// The `Resized` event still reconfigures when the real resize lands. On
    /// the asynchronous path it now arrives with the size the surface was
    /// already given, so `resize` early-returns and the event costs nothing;
    /// when the compositor lands on a different size after all, the event is
    /// still what corrects it.
    fn fit_window_height(&mut self, model: &ViewModel) -> PhysicalSize<u32> {
        let appearance = resolved_appearance(&self.egui_context);
        let current = self.window.inner_size();
        let request = window_height_request(
            model,
            current,
            self.expanded_height,
            &appearance.palette.metrics,
            self.window.scale_factor(),
        );
        let target = request.height;
        if current.height == target {
            return current;
        }

        // Live size changes must not push an otherwise fitting window below
        // the monitor. Do not recenter on every row-count change.
        if let (Some(monitor), Ok(position)) = (
            self.window
                .current_monitor()
                .or_else(|| self.window.primary_monitor()),
            self.window.outer_position(),
        ) {
            let outer = self.window.outer_size();
            let outer_height = target.saturating_add(outer.height.saturating_sub(current.height));
            let next_position = contained_window_position(
                position,
                PhysicalSize::new(outer.width, outer_height),
                monitor.position(),
                monitor.size(),
            );
            if next_position != position {
                self.window.set_outer_position(next_position);
            }
        }
        let granted = self.window.request_inner_size(request);
        let next = next_frame_size(current, target, granted);
        self.resize(next.width, next.height);
        next
    }

    fn draw(&mut self, model: &ViewModel) -> Result<DrawResult, RendererError> {
        let frame_size = self.fit_window_height(model);
        let mut input = self.egui_state.take_egui_input(self.window.as_ref());
        // `take_egui_input` reads the window's *current* inner size, which on a
        // backend that resizes asynchronously is still the outgoing one. Laying
        // the frame out at that size and presenting it into the taller window
        // is what stretched the query field for a frame, so egui is told the
        // size the surface was just configured to instead. egui works in
        // logical points, hence the division by the scale factor; the
        // `ScreenDescriptor` built below reads the same surface configuration,
        // so layout, surface and render all describe one frame.
        let points = (self.window.scale_factor() as f32).max(f32::MIN_POSITIVE);
        input.screen_rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(
                frame_size.width as f32 / points,
                frame_size.height as f32 / points,
            ),
        ));
        // The window's own shape follows the frame, because the preference
        // that decides it can be changed while the launcher is running.
        self.apply_window_rounding(model.rounded_corners);
        let mut typed_submissions = Vec::new();
        let NativeUiFrame { output, commands } = build_launcher_frame_with_transparency(
            &self.egui_context,
            input,
            model,
            self.transparent,
            true,
            &mut self.typed_editor,
            &mut typed_submissions,
        );
        let egui::FullOutput {
            platform_output,
            textures_delta,
            shapes,
            pixels_per_point,
            viewport_output,
        } = output;
        let repaint_after = viewport_output
            .get(&egui::ViewportId::ROOT)
            .map_or(Duration::MAX, |output| output.repaint_delay);
        self.egui_state
            .handle_platform_output(self.window.as_ref(), platform_output);
        // Web pages publish their own IME output during layout, so the same
        // egui-winit path enables composition and scales their caret geometry.

        for (texture_id, image_delta) in &textures_delta.set {
            self.renderer
                .update_texture(&self.device, &self.queue, *texture_id, image_delta);
        }
        let paint_jobs = self.egui_context.tessellate(shapes, pixels_per_point);
        let screen = ScreenDescriptor {
            size_in_pixels: [self.surface_config.width, self.surface_config.height],
            pixels_per_point,
        };

        let frame = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.surface_config);
                for texture_id in &textures_delta.free {
                    self.renderer.free_texture(texture_id);
                }
                return Ok(DrawResult {
                    commands,
                    typed_submissions,
                    presented_at: None,
                    repaint_after,
                    retry: true,
                });
            }
            Err(wgpu::SurfaceError::Timeout) => {
                for texture_id in &textures_delta.free {
                    self.renderer.free_texture(texture_id);
                }
                return Ok(DrawResult {
                    commands,
                    typed_submissions,
                    presented_at: None,
                    repaint_after,
                    retry: true,
                });
            }
            Err(wgpu::SurfaceError::OutOfMemory) => {
                return Err(RendererError::SurfaceOutOfMemory);
            }
        };
        let suboptimal = frame.suboptimal;
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("crikey launcher encoder"),
            });
        let mut command_buffers =
            self.renderer
                .update_buffers(&self.device, &self.queue, &mut encoder, &paint_jobs, &screen);
        {
            // The shape decides this, not the theme: whatever the canvas is
            // filled with, the corners the panel leaves unpainted keep whatever
            // was cleared here.
            let color = clear_color(self.shaped, &resolved_appearance(&self.egui_context).palette);
            let render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("crikey launcher render pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            self.renderer
                .render(&mut render_pass.forget_lifetime(), &paint_jobs, &screen);
        }
        command_buffers.push(encoder.finish());
        self.queue.submit(command_buffers);
        frame.present();
        let presented_at = Instant::now();
        for texture_id in &textures_delta.free {
            self.renderer.free_texture(texture_id);
        }
        if suboptimal {
            self.surface.configure(&self.device, &self.surface_config);
        }

        Ok(DrawResult {
            commands,
            typed_submissions,
            presented_at: Some(presented_at),
            repaint_after,
            retry: false,
        })
    }
}

struct DrawResult {
    commands: Vec<UiCommand>,
    typed_submissions: Vec<crate::TypedInputSubmission>,
    presented_at: Option<Instant>,
    repaint_after: Duration,
    retry: bool,
}

/// Decides whether a `WindowEvent::Focused` means the user clicked away.
///
/// Three conditions have to hold together, and each one rules out a way the
/// launcher could dismiss itself:
///
/// * `focused` must be false. Gaining focus is never a dismissal.
/// * `active` must be true. A `Focused(false)` for a window that is already
///   hidden -- the one the compositor sends as the unmap takes effect -- is not
///   a click-away, and dismissing again would push a second `Dismiss` at the
///   host for a session it has already closed.
/// * `had_focus` must be true. `GraphicsState::show` focuses the window
///   programmatically, so a genuine click-away is always preceded by a
///   `Focused(true)`. Requiring it is what keeps a backend that never grants
///   focus at all, such as Xvfb without a window manager, from closing the
///   launcher the moment it opens.
fn should_dismiss_on_focus_change(focused: bool, active: bool, had_focus: bool) -> bool {
    !focused && active && had_focus
}
fn native_web_modifiers(modifiers: ModifiersState) -> u32 {
    // Winit exposes no active CapsLock/NumLock state. Do not guess it by
    // toggling on keypresses: locks can change while this window is unfocused.
    (u32::from(modifiers.shift_key()) * WEB_MODIFIER_SHIFT)
        | (u32::from(modifiers.control_key()) * WEB_MODIFIER_CONTROL)
        | (u32::from(modifiers.alt_key()) * WEB_MODIFIER_ALT)
        | (u32::from(modifiers.super_key()) * WEB_MODIFIER_META)
}

fn native_web_button(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => WEB_POINTER_BUTTON_LEFT,
        MouseButton::Middle => WEB_POINTER_BUTTON_MIDDLE,
        MouseButton::Right => WEB_POINTER_BUTTON_RIGHT,
        MouseButton::Back => 8,
        MouseButton::Forward => 9,
        MouseButton::Other(button) => u32::from(button),
    }
}

fn web_logical_position(position: PhysicalPosition<f64>, pixels_per_point: f64) -> egui::Pos2 {
    egui::pos2(
        (position.x / pixels_per_point) as f32,
        (position.y / pixels_per_point) as f32,
    )
}

fn web_key_input(
    surface_id: u64,
    timestamp_ms: u64,
    event: &KeyEvent,
    modifiers: ModifiersState,
) -> WebSurfaceInput {
    WebSurfaceInput::Key {
        surface_id,
        timestamp_ms,
        pressed: event.state == ElementState::Pressed,
        keysym: x_keysym(event.logical_key.as_ref(), event.location),
        hardware_keycode: web_hardware_keycode(event.physical_key),
        repeat: event.repeat,
        modifiers: native_web_modifiers(modifiers),
    }
}

fn web_hardware_keycode(physical_key: PhysicalKey) -> u32 {
    if matches!(
        physical_key,
        PhysicalKey::Unidentified(NativeKeyCode::Unidentified)
    ) {
        return 0;
    }
    let scancode = physical_key.to_scancode();
    // Winit subtracts eight from X11/Wayland keycodes; libwpe/WebKit requires
    // the XKB keycode, not the evdev code (for example KeyA is 38, not 30).
    #[cfg(target_os = "linux")]
    let scancode = scancode.and_then(|code| code.checked_add(8));
    scancode.unwrap_or(0)
}

fn unicode_keysym(character: char) -> u32 {
    let codepoint = character as u32;
    if (0x20..=0x7e).contains(&codepoint) || (0xa0..=0xff).contains(&codepoint) {
        codepoint
    } else {
        0x0100_0000 | codepoint
    }
}

/// Best X keysym exposed by winit's logical key.
///
/// Native XKB keysyms are retained when available. Other backends expose only
/// logical keys and their location; an unrepresentable key remains zero rather
/// than fabricating printable text (in particular for dead keys).
fn x_keysym(key: Key<&str>, location: KeyLocation) -> u32 {
    if location == KeyLocation::Numpad {
        match key {
            Key::Character("0") => return 0xffb0,
            Key::Character("1") => return 0xffb1,
            Key::Character("2") => return 0xffb2,
            Key::Character("3") => return 0xffb3,
            Key::Character("4") => return 0xffb4,
            Key::Character("5") => return 0xffb5,
            Key::Character("6") => return 0xffb6,
            Key::Character("7") => return 0xffb7,
            Key::Character("8") => return 0xffb8,
            Key::Character("9") => return 0xffb9,
            Key::Character("*") => return 0xffaa,
            Key::Character("+") => return 0xffab,
            Key::Character(",") => return 0xffac,
            Key::Character("-") => return 0xffad,
            Key::Character(".") => return 0xffae,
            Key::Character("/") => return 0xffaf,
            Key::Character("=") => return 0xffbd,
            Key::Named(NamedKey::Enter) => return 0xff8d,
            Key::Named(NamedKey::Space) => return 0xff80,
            Key::Named(NamedKey::Tab) => return 0xff89,
            Key::Named(NamedKey::Home) => return 0xff95,
            Key::Named(NamedKey::ArrowLeft) => return 0xff96,
            Key::Named(NamedKey::ArrowUp) => return 0xff97,
            Key::Named(NamedKey::ArrowRight) => return 0xff98,
            Key::Named(NamedKey::ArrowDown) => return 0xff99,
            Key::Named(NamedKey::PageUp) => return 0xff9a,
            Key::Named(NamedKey::PageDown) => return 0xff9b,
            Key::Named(NamedKey::End) => return 0xff9c,
            Key::Named(NamedKey::Clear) => return 0xff9d,
            Key::Named(NamedKey::Insert) => return 0xff9e,
            Key::Named(NamedKey::Delete) => return 0xff9f,
            _ => {}
        }
    }
    let right = location == KeyLocation::Right;
    match key {
        Key::Character(text) => {
            let mut characters = text.chars();
            let first = characters.next();
            match (first, characters.next()) {
                (Some(character), None) => unicode_keysym(character),
                _ => 0,
            }
        }
        Key::Unidentified(NativeKey::Xkb(keysym)) => keysym,
        Key::Named(named) => match named {
            NamedKey::Backspace => 0xff08,
            NamedKey::Tab => 0xff09,
            NamedKey::Clear => 0xff0b,
            NamedKey::Enter => 0xff0d,
            NamedKey::Pause => 0xff13,
            NamedKey::ScrollLock => 0xff14,
            NamedKey::Escape => 0xff1b,
            NamedKey::PrintScreen => 0xff61,
            NamedKey::ContextMenu => 0xff67,
            NamedKey::Help => 0xff6a,
            NamedKey::Cancel => 0xff69,
            NamedKey::Select => 0xff60,
            NamedKey::Execute => 0xff62,
            NamedKey::Find => 0xff68,
            NamedKey::Undo => 0xff65,
            NamedKey::Redo => 0xff66,
            NamedKey::Home => 0xff50,
            NamedKey::ArrowLeft => 0xff51,
            NamedKey::ArrowUp => 0xff52,
            NamedKey::ArrowRight => 0xff53,
            NamedKey::ArrowDown => 0xff54,
            NamedKey::PageUp => 0xff55,
            NamedKey::PageDown => 0xff56,
            NamedKey::End => 0xff57,
            NamedKey::Insert => 0xff63,
            NamedKey::NumLock => 0xff7f,
            NamedKey::F1 => 0xffbe,
            NamedKey::F2 => 0xffbf,
            NamedKey::F3 => 0xffc0,
            NamedKey::F4 => 0xffc1,
            NamedKey::F5 => 0xffc2,
            NamedKey::F6 => 0xffc3,
            NamedKey::F7 => 0xffc4,
            NamedKey::F8 => 0xffc5,
            NamedKey::F9 => 0xffc6,
            NamedKey::F10 => 0xffc7,
            NamedKey::F11 => 0xffc8,
            NamedKey::F12 => 0xffc9,
            NamedKey::F13 => 0xffca,
            NamedKey::F14 => 0xffcb,
            NamedKey::F15 => 0xffcc,
            NamedKey::F16 => 0xffcd,
            NamedKey::F17 => 0xffce,
            NamedKey::F18 => 0xffcf,
            NamedKey::F19 => 0xffd0,
            NamedKey::F20 => 0xffd1,
            NamedKey::F21 => 0xffd2,
            NamedKey::F22 => 0xffd3,
            NamedKey::F23 => 0xffd4,
            NamedKey::F24 => 0xffd5,
            NamedKey::F25 => 0xffd6,
            NamedKey::F26 => 0xffd7,
            NamedKey::F27 => 0xffd8,
            NamedKey::F28 => 0xffd9,
            NamedKey::F29 => 0xffda,
            NamedKey::F30 => 0xffdb,
            NamedKey::F31 => 0xffdc,
            NamedKey::F32 => 0xffdd,
            NamedKey::F33 => 0xffde,
            NamedKey::F34 => 0xffdf,
            NamedKey::F35 => 0xffe0,
            NamedKey::Shift => {
                if right {
                    0xffe2
                } else {
                    0xffe1
                }
            }
            NamedKey::Control => {
                if right {
                    0xffe4
                } else {
                    0xffe3
                }
            }
            NamedKey::CapsLock => 0xffe5,
            NamedKey::Meta => {
                if right {
                    0xffe8
                } else {
                    0xffe7
                }
            }
            NamedKey::Super => {
                if right {
                    0xffec
                } else {
                    0xffeb
                }
            }
            NamedKey::Alt => {
                if right {
                    0xffea
                } else {
                    0xffe9
                }
            }
            NamedKey::AltGraph => 0xfe03,
            NamedKey::Delete => 0xffff,
            NamedKey::Space => 0x20,
            _ => 0,
        },
        Key::Dead(_) | Key::Unidentified(_) => 0,
    }
}

fn byte_offset_to_char_index(text: &str, byte: usize) -> u32 {
    if byte >= text.len() {
        return text.chars().count().try_into().unwrap_or(u32::MAX);
    }
    let mut offset = 0u32;
    for (at, _) in text.char_indices() {
        if at == byte {
            return offset;
        }
        if at > byte {
            return offset.saturating_sub(1);
        }
        offset = offset.saturating_add(1);
    }
    offset
}

fn native_shortcut_capture(key: Key<&str>, modifiers: ModifiersState, target: &str) -> UiCommand {
    if key == Key::Named(NamedKey::Escape) {
        return UiCommand::CancelShortcutCapture;
    }
    let key_name = match key {
        Key::Character(" ") => "Space".into(),
        Key::Character(text) => text.to_uppercase(),
        Key::Named(NamedKey::ArrowUp) => "Up".into(),
        Key::Named(NamedKey::ArrowDown) => "Down".into(),
        Key::Named(NamedKey::ArrowLeft) => "Left".into(),
        Key::Named(NamedKey::ArrowRight) => "Right".into(),
        Key::Named(named) => format!("{named:?}"),
        _ => String::new(),
    };
    let mut chord = String::new();
    for (pressed, name) in [
        (modifiers.control_key(), "Ctrl+"),
        (modifiers.alt_key(), "Alt+"),
        (modifiers.shift_key(), "Shift+"),
        (modifiers.super_key(), "Super+"),
    ] {
        if pressed {
            chord.push_str(name);
        }
    }
    chord.push_str(&key_name);
    match crikey_platform::Accelerator::parse(&chord) {
        Ok(chord) => UiCommand::RecordShortcut(chord.canonical()),
        Err(_) => UiCommand::BeginShortcutCapture(target.into()),
    }
}

#[cfg(test)]
mod settings_input_boundary_tests {
    use super::*;

    fn build_launcher_frame(
        context: &egui::Context,
        mut input: RawInput,
        model: &ViewModel,
    ) -> NativeUiFrame {
        // These fixtures deliver distinct single clicks. Pinned egui counts
        // rapid clicks across different targets as double/triple clicks too.
        let time = context.data_mut(|data| {
            let time = data.get_temp_mut_or_default::<f64>(egui::Id::new("settings-boundary-input-time"));
            *time += 1.0;
            *time
        });
        input.time = Some(time);
        super::build_launcher_frame(context, input, model)
    }

    fn input(events: Vec<egui::Event>) -> RawInput {
        RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(720.0, 900.0),
            )),
            focused: true,
            events,
            ..Default::default()
        }
    }
    fn center(frame: &NativeUiFrame, label: &str) -> egui::Pos2 {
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
            .unwrap_or_else(|| panic!("missing painted native target: {label}"))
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

    #[test]
    fn navigation_reload_keeps_native_settings_backspace_in_the_real_editor() {
        let context = create_launcher_context();
        let mut state = crate::LauncherViewModel::new();
        state.activate();
        state.open_settings(None);
        let view_id = state.view().unwrap().0;
        let key = "plugins.native.sample.settings.text";
        state.set_settings_management(crate::settings_management::Panel {
            view: Some(view_id),
            config: 1,
            schema: 1,
            projection_config: 1,
            projection_schema: 1,
            authoritative: true,
            fields: Arc::from([crate::settings_management::Field {
                key: key.into(),
                label: "Text".into(),
                description: String::new(),
                category: "Plugins".into(),
                plugin: Some(crikey_core::PluginId("native.sample".into())),
                value: "ab".into(),
                source: "user".into(),
                restart: false,
                secret: false,
                control: crate::SettingControl::Text,
                max_bytes: 8192,
                value_available: true,
            }]),
            ..Default::default()
        });
        let settings = state.frame().unwrap();
        let painted = build_launcher_frame(&context, input(Vec::new()), &settings);
        build_launcher_frame(&context, input(click(center(&painted, "ab"))), &settings);
        let editor = egui::Id::new(("managed-setting", Some(view_id.get()), key, false)).with("text");
        assert_eq!(context.memory(|memory| memory.focused()), Some(editor));
        let key_event = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        build_launcher_frame(&context, input(vec![key_event(egui::Key::End)]), &settings);
        let mut queued = input(vec![key_event(egui::Key::Backspace), key_event(egui::Key::Enter)]);
        let mut native = NativeNavigationInput::default();
        native.record(&queued.events, 0, ModifiersState::empty());
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        let map_b = Arc::new(
            crate::navigation::CompiledNavigation::compile(
                crate::navigation::NavigationStyle::Default,
                r#"{"activate":["F8"]}"#,
            )
            .unwrap(),
        );
        apply_native_navigation(&context, &mut queued, &map_b);
        let frame = build_launcher_frame(&context, queued, &settings);
        fn apply(state: &mut crate::LauncherViewModel, command: UiCommand, edits: &mut Vec<String>) {
            match state.apply(command) {
                Some(crate::UiEffect::InputBatch {
                    continuation,
                    commands,
                }) => {
                    for command in commands {
                        apply(state, command, edits);
                    }
                    if let Some(token) = continuation {
                        state.finish_input_batch(token);
                    }
                }
                Some(crate::UiEffect::ManageSettings(crate::settings_management::Request::Edit {
                    draft,
                    ..
                })) => edits.push(draft),
                None => {}
                effect => panic!("unexpected editor effect: {effect:?}"),
            }
        }
        let mut edits = Vec::new();
        for command in frame.commands {
            apply(&mut state, command, &mut edits);
        }
        assert_eq!(
            edits,
            ["a"],
            "map publication must not swallow a native editor deletion"
        );
    }

    #[test]
    fn settings_edit_prefix_and_tabs_follow_real_controls_without_retargeting_text() {
        fn apply(
            state: &mut crate::LauncherViewModel,
            command: UiCommand,
            edits: &mut Vec<(String, String)>,
        ) {
            match state.apply(command) {
                Some(crate::UiEffect::InputBatch {
                    continuation,
                    commands,
                }) => {
                    for command in commands {
                        apply(state, command, edits);
                    }
                    if let Some(token) = continuation {
                        state.finish_input_batch(token);
                    }
                }
                Some(crate::UiEffect::ManageSettings(crate::settings_management::Request::Edit {
                    key,
                    draft,
                    ..
                })) => edits.push((key, draft)),
                None => {}
                effect => panic!("unexpected Settings traversal effect: {effect:?}"),
            }
        }
        fn paint(
            context: &egui::Context,
            state: &mut crate::LauncherViewModel,
            view: &mut ViewModel,
            events: Vec<egui::Event>,
            edits: &mut Vec<(String, String)>,
        ) -> NativeUiFrame {
            let mut frame = build_launcher_frame(context, input(events), view);
            for command in frame.commands.drain(..) {
                apply(state, command, edits);
            }
            if let Some(current) = state.frame() {
                *view = current;
            }
            frame
        }
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        for (tabs, backward) in [(1, false), (3, false), (1, true)] {
            let context = create_launcher_context();
            let mut state = crate::LauncherViewModel::new();
            state.activate();
            state.open_settings(None);
            let view_id = state.view().unwrap().0;
            let first_key = "plugins.native.sample.settings.first";
            let second_key = "plugins.native.sample.settings.second";
            let field = |key: &str, label: &str, value: &str| crate::settings_management::Field {
                key: key.into(),
                label: label.into(),
                description: String::new(),
                category: "Plugins".into(),
                plugin: Some(crikey_core::PluginId("native.sample".into())),
                value: value.into(),
                source: "user".into(),
                restart: false,
                secret: false,
                control: crate::SettingControl::Text,
                max_bytes: 8192,
                value_available: true,
            };
            state.set_settings_management(crate::settings_management::Panel {
                view: Some(view_id),
                config: 1,
                schema: 1,
                projection_config: 1,
                projection_schema: 1,
                authoritative: true,
                fields: Arc::from([
                    field(first_key, "First", "left"),
                    field(second_key, "Second", if backward { "right" } else { "" }),
                ]),
                ..Default::default()
            });
            let mut view = state.frame().unwrap();
            let mut edits = Vec::new();
            let first = paint(&context, &mut state, &mut view, vec![], &mut edits);
            paint(
                &context,
                &mut state,
                &mut view,
                click(center(&first, if backward { "right" } else { "left" })),
                &mut edits,
            );
            let first_id =
                egui::Id::new(("managed-setting", Some(view_id.get()), first_key, false)).with("text");
            let second_id =
                egui::Id::new(("managed-setting", Some(view_id.get()), second_key, false)).with("text");
            assert_eq!(
                context.memory(|memory| memory.focused()),
                Some(if backward { second_id } else { first_id })
            );
            // Select the real focused editor's existing value without changing
            // the draft or enabling its Save/Discard controls yet.
            paint(
                &context,
                &mut state,
                &mut view,
                vec![egui::Event::Key {
                    key: egui::Key::A,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                }],
                &mut edits,
            );
            let mut events = if backward {
                vec![
                    egui::Event::Key {
                        key: egui::Key::Tab,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::SHIFT,
                    },
                    egui::Event::Key {
                        key: egui::Key::A,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::COMMAND,
                    },
                ]
            } else {
                let mut events = vec![egui::Event::Text("A".into())];
                events.extend((0..tabs).map(|_| key(egui::Key::Tab)));
                events
            };
            events.push(egui::Event::Text("B".into()));
            let mut rendered = paint(&context, &mut state, &mut view, events, &mut edits);
            // Each Tab is delivered once, after its preceding prefix receipt;
            // its suffix waits for egui's actual focus resolution and receipt.
            for _ in 0..(2 * tabs + 1) {
                if !has_action_input(&context) {
                    break;
                }
                rendered = paint(&context, &mut state, &mut view, vec![], &mut edits);
            }
            assert!(
                !has_action_input(&context),
                "every correlated traversal must settle"
            );
            assert!(edits.is_empty(), "typing or traversing must not save");
            if backward {
                assert_eq!(
                    context.memory(|memory| memory.focused()),
                    Some(first_id),
                    "the delayed Shift+Tab destination must survive the empty receipt turn"
                );
                center(&rendered, "B");
                center(&rendered, "right");
                paint(
                    &context,
                    &mut state,
                    &mut view,
                    vec![key(egui::Key::Enter)],
                    &mut edits,
                );
                assert_eq!(edits, vec![(first_key.into(), "B".into())]);
                continue;
            }
            center(&rendered, "A");
            if tabs == 1 {
                let focused = context
                    .memory(|memory| memory.focused())
                    .expect("Tab reaches a real control");
                assert_ne!(focused, first_id, "B must not be sent back to the prefix owner");
                assert_ne!(focused, second_id, "enabled Save precedes the second field");
                assert!(!rendered.output.shapes.iter().any(|shape| matches!(&shape.shape,
                    egui::Shape::Text(text) if text.galley.text() == "AB" || text.galley.text() == "B")));
                // A deliberate keyboard press on the actual focused control
                // proves it is Save, without guessing or injecting its id.
                paint(
                    &context,
                    &mut state,
                    &mut view,
                    vec![key(egui::Key::Space)],
                    &mut edits,
                );
                assert_eq!(edits, vec![(first_key.into(), "A".into())]);
            } else {
                // Three real Tabs visit Save, Discard, then the second field.
                assert_eq!(context.memory(|memory| memory.focused()), Some(second_id));
                center(&rendered, "B");
                paint(
                    &context,
                    &mut state,
                    &mut view,
                    vec![key(egui::Key::Enter)],
                    &mut edits,
                );
                assert_eq!(edits, vec![(second_key.into(), "B".into())]);
                let first_value = center(&rendered, "A");
                let mut events = click(first_value);
                events.push(key(egui::Key::Enter));
                paint(&context, &mut state, &mut view, events, &mut edits);
                assert_eq!(
                    edits,
                    vec![(second_key.into(), "B".into()), (first_key.into(), "A".into()),]
                );
            }
        }
    }

    #[test]
    fn focused_settings_field_ignores_meta_enter_without_losing_text_or_focus() {
        fn apply(state: &mut crate::LauncherViewModel, command: UiCommand, edits: &mut Vec<String>) {
            match state.apply(command) {
                Some(crate::UiEffect::InputBatch {
                    continuation,
                    commands,
                }) => {
                    for command in commands {
                        apply(state, command, edits);
                    }
                    if let Some(token) = continuation {
                        state.finish_input_batch(token);
                    }
                }
                Some(crate::UiEffect::ManageSettings(crate::settings_management::Request::Edit {
                    draft,
                    ..
                })) => edits.push(draft),
                None => {}
                effect => panic!("unexpected ordinary Settings effect: {effect:?}"),
            }
        }
        let enter = || egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        for (coalesced, search_transition) in [(false, false), (true, false), (false, true), (true, true)] {
            let context = create_launcher_context();
            let mut state = crate::LauncherViewModel::new();
            state.activate();
            state.open_settings(None);
            let view_id = state.view().unwrap().0;
            let key = "plugins.native.sample.settings.public";
            state.set_settings_management(crate::settings_management::Panel {
                view: Some(view_id),
                config: 1,
                schema: 1,
                projection_config: 1,
                projection_schema: 1,
                authoritative: true,
                fields: Arc::from([crate::settings_management::Field {
                    key: key.into(),
                    label: "Public".into(),
                    description: String::new(),
                    category: "Plugins".into(),
                    plugin: Some(crikey_core::PluginId("native.sample".into())),
                    value: "seed".into(),
                    source: "user".into(),
                    restart: false,
                    secret: false,
                    control: crate::SettingControl::Text,
                    max_bytes: 8192,
                    value_available: true,
                }]),
                ..Default::default()
            });
            let mut view = state.frame().unwrap();
            let mut painted = build_launcher_frame(&context, input(vec![]), &view);
            let position = center(&painted, "seed");
            let focus_position = if search_transition {
                center(&painted, "Search settings by name, description, or plugin")
            } else {
                position
            };
            let mut edits = Vec::new();
            for command in painted.commands.drain(..) {
                apply(&mut state, command, &mut edits);
            }
            if let Some(current) = state.frame() {
                view = current;
            }
            let focused = build_launcher_frame(&context, input(click(focus_position)), &view);
            for command in focused.commands {
                apply(&mut state, command, &mut edits);
            }
            if let Some(current) = state.frame() {
                view = current;
            }
            let field = egui::Id::new(("managed-setting", Some(view_id.get()), key, false)).with("text");
            if search_transition {
                assert_ne!(context.memory(|memory| memory.focused()), Some(field));
            } else {
                assert_eq!(context.memory(|memory| memory.focused()), Some(field));
            }
            // No private field participates. Either this field owns the batch
            // initially, or the real Search-to-field pointer transition comes
            // before its edits in the same batch.
            let mut events = if search_transition {
                click(position)
            } else {
                Vec::new()
            };
            let select_index = events.len();
            events.push(egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            });
            let mut native = NativeNavigationInput::default();
            native.record(
                &events,
                select_index,
                if cfg!(target_os = "macos") {
                    ModifiersState::SUPER
                } else {
                    ModifiersState::CONTROL
                },
            );
            events.push(egui::Event::Text("A".into()));
            let meta_index = events.len();
            events.push(enter());
            native.record(&events, meta_index, ModifiersState::SUPER);
            if coalesced {
                events.push(egui::Event::Text("B".into()));
                let plain_index = events.len();
                events.push(enter());
                native.record(&events, plain_index, ModifiersState::empty());
            }
            context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
            let frame = build_launcher_frame(&context, input(events), &view);
            for command in frame.commands {
                apply(&mut state, command, &mut edits);
            }
            if let Some(current) = state.frame() {
                view = current;
            }
            if !coalesced {
                assert!(edits.is_empty(), "Meta+Enter alone must not save");
                assert_eq!(
                    context.memory(|memory| memory.focused()),
                    Some(field),
                    "Meta+Enter must not surrender the existing ordinary editor owner"
                );
                let events = vec![egui::Event::Text("B".into()), enter()];
                let mut native = NativeNavigationInput::default();
                native.record(&events, 1, ModifiersState::empty());
                context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
                let frame = build_launcher_frame(&context, input(events), &view);
                for command in frame.commands {
                    apply(&mut state, command, &mut edits);
                }
                if let Some(current) = state.frame() {
                    view = current;
                }
            }
            assert_eq!(
                edits,
                vec!["AB".to_owned()],
                "only the later plain Enter saves, including all of its text prefix"
            );
            let frame = build_launcher_frame(&context, input(vec![]), &view);
            for command in frame.commands {
                apply(&mut state, command, &mut edits);
            }
            assert_eq!(edits, vec!["AB".to_owned()], "repaint cannot replay Save");
        }
    }

    #[test]
    fn settings_owner_streams_keep_meta_enter_out_of_private_and_public_saves() {
        fn apply(
            state: &mut crate::LauncherViewModel,
            command: UiCommand,
            edits: &mut Vec<(String, String)>,
        ) {
            match state.apply(command) {
                Some(crate::UiEffect::InputBatch {
                    continuation,
                    commands,
                }) => {
                    for command in commands {
                        apply(state, command, edits);
                    }
                    if let Some(token) = continuation {
                        state.finish_input_batch(token);
                    }
                }
                Some(crate::UiEffect::ManageSettings(crate::settings_management::Request::Edit {
                    key,
                    draft,
                    ..
                })) => edits.push((key, draft)),
                None => {}
                effect => panic!("unexpected Settings host effect: {effect:?}"),
            }
        }
        for public in [false, true] {
            let context = create_launcher_context();
            let mut state = crate::LauncherViewModel::new();
            state.activate();
            state.open_settings(None);
            let view_id = state.view().unwrap().0;
            let field = |key: &str, secret| crate::settings_management::Field {
                key: key.into(),
                label: if secret { "Secret" } else { "Public" }.into(),
                description: String::new(),
                category: "Plugins".into(),
                plugin: Some(crikey_core::PluginId("native.sample".into())),
                value: if secret { "" } else { "visible" }.into(),
                source: "unset".into(),
                restart: false,
                secret,
                control: crate::SettingControl::Text,
                max_bytes: 8192,
                value_available: true,
            };
            state.set_settings_management(crate::settings_management::Panel {
                view: Some(view_id),
                config: 1,
                schema: 1,
                projection_config: 1,
                projection_schema: 1,
                authoritative: true,
                fields: Arc::from([
                    field("plugins.native.sample.settings.public", false),
                    field("plugins.native.sample.settings.secret", true),
                ]),
                ..Default::default()
            });
            let mut view = state.frame().unwrap();
            let mut painted = build_launcher_frame(&context, input(vec![]), &view);
            let mut edits = Vec::new();
            for command in painted.commands.drain(..) {
                apply(&mut state, command, &mut edits);
            }
            if let Some(current) = state.frame() {
                view = current;
            }
            let focused =
                build_launcher_frame(&context, input(click(center(&painted, "Enter secret"))), &view);
            for command in focused.commands {
                apply(&mut state, command, &mut edits);
            }
            if let Some(current) = state.frame() {
                view = current;
            }
            let mut events = vec![egui::Event::Text("private-prefix".into())];
            if public {
                events.extend(click(center(&painted, "visible")));
                events.push(egui::Event::Text("-suffix".into()));
            }
            let key_index = events.len();
            events.push(egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
            let mut native = NativeNavigationInput::default();
            native.record(&events, key_index, ModifiersState::SUPER);
            context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
            let frame = build_launcher_frame(&context, input(events), &view);
            for command in frame.commands {
                apply(&mut state, command, &mut edits);
            }
            assert!(edits.is_empty(), "Meta+Enter must not save either owner");
            if let Some(current) = state.frame() {
                view = current;
            }
            let events = vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }];
            let mut native = NativeNavigationInput::default();
            native.record(&events, 0, ModifiersState::empty());
            context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
            let frame = build_launcher_frame(&context, input(events), &view);
            for command in frame.commands {
                apply(&mut state, command, &mut edits);
            }
            assert_eq!(edits.len(), 1, "the later plain Enter saves exactly once");
            assert_eq!(
                edits[0].0,
                if public {
                    "plugins.native.sample.settings.public"
                } else {
                    "plugins.native.sample.settings.secret"
                }
            );
            if public {
                assert!(edits[0].1.contains("-suffix"));
                assert_eq!(edits[0].1.replace("-suffix", ""), "visible");
                assert!(!edits[0].1.contains("private-prefix"));
            } else {
                assert_eq!(edits[0].1, "private-prefix");
            }
            if let Some(current) = state.frame() {
                view = current;
            }
            let frame = build_launcher_frame(&context, input(vec![]), &view);
            for command in frame.commands {
                apply(&mut state, command, &mut edits);
            }
            assert_eq!(edits.len(), 1, "repaint cannot replay Save");
        }
    }

    #[test]
    fn native_settings_escape_retires_queued_private_paste_before_root_pointer_and_text() {
        fn apply_root(state: &mut crate::LauncherViewModel, command: UiCommand, activations: &mut usize) {
            if matches!(command, UiCommand::ApplyInputBatch { .. }) {
                let Some(crate::UiEffect::InputBatch {
                    continuation,
                    commands,
                }) = state.apply(command)
                else {
                    panic!("the actual root batch must be admitted");
                };
                for command in commands {
                    apply_root(state, command, activations);
                }
                if let Some(token) = continuation {
                    state.finish_input_batch(token);
                }
                return;
            }
            match &command {
                UiCommand::ExecuteDefault => *activations += 1,
                UiCommand::SetQuery(_) | UiCommand::SetLogicalScroll { .. } => {}
                command => panic!("unexpected root command after Settings retirement: {command:?}"),
            }
            assert!(matches!(
                state.apply(command),
                None | Some(crate::UiEffect::Query(_))
            ));
        }
        let context = create_launcher_context();
        set_launcher_navigation(
            &context,
            Arc::new(
                crate::navigation::CompiledNavigation::compile(
                    crate::navigation::NavigationStyle::Default,
                    r#"{"activate":["F8"]}"#,
                )
                .unwrap(),
            ),
        );
        let mut launcher = crate::LauncherViewModel::new();
        launcher.activate();
        let root = launcher.frame().unwrap();
        let root_paint = build_launcher_frame(&context, input(Vec::new()), &root);
        let root_target = center(&root_paint, "Search apps, files, and actions");
        launcher.open_settings(None);
        let view = launcher.view().unwrap().0;
        let key = "plugins.native.sample.settings.token";
        launcher.set_settings_management(crate::settings_management::Panel {
            view: Some(view),
            config: 1,
            schema: 1,
            projection_config: 1,
            projection_schema: 1,
            authoritative: true,
            fields: Arc::from([crate::settings_management::Field {
                key: key.into(),
                label: "Token".into(),
                description: String::new(),
                category: "Plugins".into(),
                plugin: Some(crikey_core::PluginId("native.sample".into())),
                value: String::new(),
                source: "unset".into(),
                restart: false,
                secret: true,
                control: crate::SettingControl::Text,
                max_bytes: 8192,
                value_available: true,
            }]),
            ..Default::default()
        });
        let settings = launcher.frame().unwrap();
        let painted = build_launcher_frame(&context, input(Vec::new()), &settings);
        let mask = center(&painted, "Enter secret");
        build_launcher_frame(&context, input(click(mask)), &settings);
        let private = egui::Id::new(("managed-setting", Some(view.get()), key, true)).with("private-input");
        assert_eq!(context.memory(|memory| memory.focused()), Some(private));

        let canary = "native-close-private-paste";
        let mut queued = input(vec![egui::Event::Paste(canary.into())]);
        let cancel = translate_keyboard(
            Key::Named(NamedKey::Escape),
            ElementState::Pressed,
            ModifiersState::empty(),
            Some(&settings),
            false,
            &crate::navigation::CompiledNavigation::default(),
            navigation_owner(&context, Some(&settings)),
        )
        .expect("native Escape is an immediate host command in Settings");
        assert!(matches!(cancel, UiCommand::Cancel));
        launcher.apply(cancel);
        let mut root = launcher
            .frame()
            .expect("native close publishes the restored root");
        assert!(!root.settings_open);
        // Same retirement consumer as dispatch_command, after the actual host
        // close but before it can erase the queued input's private ownership.
        retire_settings_input(&context, &mut queued);

        queued.events.extend(click(root_target));
        queued.events.push(egui::Event::Text("root-suffix".into()));
        let key_index = queued.events.len();
        queued.events.push(egui::Event::Key {
            key: egui::Key::F8,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut native = NativeNavigationInput::default();
        native.record(&queued.events, key_index, ModifiersState::SUPER);
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        // PointerActivity on the root crosses dispatch_command again before
        // redraw. It must not discard this genuinely later root input.
        launcher.apply(UiCommand::PointerActivity);
        if let Some(updated) = launcher.frame() {
            root = updated;
        }
        retire_settings_input(&context, &mut queued);
        // frame() is a publication drain, not a snapshot getter. Like the
        // native owner, retain the last publication across no-op activity.
        let painted = build_launcher_frame(&context, queued, &root);
        assert!(!format!("{:?}", painted.output.shapes).contains(canary));
        assert!(painted.commands.iter().any(|command| matches!(command,
            UiCommand::SetQuery(text) if text == "root-suffix")));
        let mut activations = 0;
        for command in painted.commands {
            apply_root(&mut launcher, command, &mut activations);
        }
        assert_eq!(
            activations, 0,
            "the genuinely later root Super+F8 must not lose its native modifiers"
        );
        root = launcher.frame().expect("the real root edit publishes its query");
        assert_eq!(root.query, "root-suffix");

        let undo = build_launcher_frame(
            &context,
            input(vec![egui::Event::Key {
                key: egui::Key::Z,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    ctrl: true,
                    command: true,
                    ..Default::default()
                },
            }]),
            &root,
        );
        assert!(!format!("{:?}", undo.output.shapes).contains(canary));
        assert!(!undo.commands.iter().any(|command| matches!(command,
            UiCommand::SetQuery(text) if text.contains(canary))));
        let events = vec![egui::Event::Key {
            key: egui::Key::F8,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        let mut native = NativeNavigationInput::default();
        native.record(&events, 0, ModifiersState::empty());
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        let activated = build_launcher_frame(&context, input(events), &root);
        for command in activated.commands {
            apply_root(&mut launcher, command, &mut activations);
        }
        assert_eq!(
            activations, 1,
            "the later plain key reaches the real root consumer exactly once"
        );
    }
}

#[cfg(test)]
mod shortcut_capture_tests {
    use super::*;

    fn command_launcher() -> crate::LauncherViewModel {
        let reference = crikey_core::CommandRef {
            provider_id: crikey_core::PluginId("native-capture".into()),
            command_id: "execute".into(),
        };
        let row = ResultRow {
            target: crate::ActionTarget::Command(reference),
            source: None,
            command_state: Some(crate::CommandRowState {
                registry_revision: 4,
                preference_revision: 7,
                available: true,
                unavailable_reason: None,
                favorite: None,
                favorite_count: 0,
                hidden: false,
                fallback: None,
                fallback_count: 0,
                aliases: Vec::new(),
                hotkey: None,
                argument_policy: crikey_core::ArgumentPolicy::Forbidden,
                argument: None,
                ranking_reset_available: false,
            }),
            label: "Native command".into(),
            description: String::new(),
            icon_reference: None,
            icon: None,
            category: "application".into(),
            plugin_name: "core".into(),
            highlights: Vec::new(),
            argument_hint: None,
            status: None,
            default_action: None,
            alternate_actions: Vec::new(),
            deferred_preview: None,
        };
        let mut launcher = crate::LauncherViewModel::new();
        launcher.activate();
        launcher.set_command_management_rows(vec![row.clone()]);
        launcher.begin_generation(crikey_core::Generation::from_raw(1));
        launcher.publish(crikey_core::Generation::from_raw(1), vec![row], false);
        launcher.apply(UiCommand::ShowActions);
        launcher
    }

    fn input(events: Vec<egui::Event>) -> RawInput {
        RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 1400.0),
            )),
            focused: true,
            events,
            ..Default::default()
        }
    }

    fn apply(launcher: &mut crate::LauncherViewModel, command: UiCommand, executions: &mut usize) {
        match launcher.apply(command) {
            Some(crate::UiEffect::InputBatch {
                continuation,
                commands,
            }) => {
                for command in commands {
                    apply(launcher, command, executions);
                }
                if let Some(token) = continuation {
                    launcher.finish_input_batch(token);
                }
            }
            Some(crate::UiEffect::InvokeCommand { .. }) => *executions += 1,
            Some(crate::UiEffect::Dismissed) => {}
            None => {}
            effect => panic!("unexpected native action effect: {effect:?}"),
        }
    }

    #[test]
    fn actions_pointer_record_owns_native_chord_and_escape_without_execution() {
        for (key, modifiers, expected) in [
            (
                Key::Named(NamedKey::F8),
                ModifiersState::CONTROL | ModifiersState::SHIFT,
                Some("Ctrl+Shift+F8"),
            ),
            (Key::Named(NamedKey::Escape), ModifiersState::empty(), None),
        ] {
            let context = create_launcher_context();
            let mut launcher = command_launcher();
            let actions = launcher.frame().unwrap();
            context.style_mut(|style| style.animation_time = 0.0);
            let mut painted = build_launcher_frame(&context, input(Vec::new()), &actions);
            let record = (0..12)
                .find_map(|_| {
                    let record = painted.output.shapes.iter().find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.text() == "Record shortcut" => {
                            let position = text.pos + text.galley.size() * 0.5;
                            shape.clip_rect.contains(position).then_some(position)
                        }
                        _ => None,
                    });
                    if record.is_some() {
                        return record;
                    }
                    let body = painted
                        .output
                        .shapes
                        .iter()
                        .find_map(|shape| match &shape.shape {
                            egui::Shape::Text(text) if text.galley.text() == "Search actions" => {
                                Some(text.pos + egui::vec2(20.0, 60.0))
                            }
                            _ => None,
                        })
                        .expect("actual Actions search anchors body scrolling");
                    painted = build_launcher_frame(
                        &context,
                        input(vec![
                            egui::Event::PointerMoved(body),
                            egui::Event::MouseWheel {
                                unit: egui::MouseWheelUnit::Point,
                                delta: egui::vec2(0.0, -60.0),
                                modifiers: egui::Modifiers::NONE,
                            },
                        ]),
                        &actions,
                    );
                    None
                })
                .expect("actual Actions Record control is reachable by scrolling");
            let clicked = build_launcher_frame(
                &context,
                input(vec![
                    egui::Event::PointerMoved(record),
                    egui::Event::PointerButton {
                        pos: record,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: record,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]),
                &actions,
            );
            let mut executions = 0;
            assert!(clicked
                .commands
                .iter()
                .any(|command| matches!(command, UiCommand::BeginShortcutCapture(_))));
            for command in clicked.commands {
                apply(&mut launcher, command, &mut executions);
            }
            let recording = launcher.frame().unwrap();
            assert!(recording.action_panel.is_some());
            assert_ne!(
                context.memory(|memory| memory.focused()),
                Some(egui::Id::new("crikey-action-search"))
            );
            let command = translate_keyboard(
                key,
                ElementState::Pressed,
                modifiers,
                Some(&recording),
                egui_popup_open(&context),
                &crate::navigation::CompiledNavigation::default(),
                navigation_owner(&context, Some(&recording)),
            )
            .expect("native ingress must capture before Actions deferral");
            apply(&mut launcher, command, &mut executions);
            let recorded = launcher.frame().unwrap();
            assert!(recorded.action_panel.is_some(), "capture must not leave Actions");
            assert!(launcher.shortcut_capture().is_none());
            assert_eq!(executions, 0);
            if let Some(expected) = expected {
                assert!(recorded
                    .setting_edits
                    .iter()
                    .any(|edit| edit.key.starts_with("capture:") && edit.value == expected));
            } else {
                assert!(!recorded
                    .setting_edits
                    .iter()
                    .any(|edit| edit.key.starts_with("capture:")));
            }
        }
    }

    #[test]
    fn live_navigation_retires_queued_old_f8_before_fresh_f8_executes_once() {
        let context = create_launcher_context();
        let map_a = Arc::new(
            crate::navigation::CompiledNavigation::compile(
                crate::navigation::NavigationStyle::Default,
                r#"{"cancel":["F8"]}"#,
            )
            .unwrap(),
        );
        let map_b = Arc::new(
            crate::navigation::CompiledNavigation::compile(
                crate::navigation::NavigationStyle::Default,
                r#"{"activate":["F8"]}"#,
            )
            .unwrap(),
        );
        set_launcher_navigation(&context, Arc::clone(&map_a));
        let mut launcher = command_launcher();
        let actions = launcher.frame().unwrap();
        build_launcher_frame(&context, input(Vec::new()), &actions);
        assert!(
            translate_keyboard(
                Key::Named(NamedKey::F8),
                ElementState::Pressed,
                ModifiersState::empty(),
                Some(&actions),
                egui_popup_open(&context),
                &map_a,
                navigation_owner(&context, Some(&actions)),
            )
            .is_none(),
            "Actions defers the actual native key to the queued adapter stream"
        );
        let key = egui::Event::Key {
            key: egui::Key::F8,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut queued = input(vec![key.clone()]);
        let mut native = NativeNavigationInput::default();
        native.record(&queued.events, 0, ModifiersState::empty());
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        let event = NativeEvent::Navigation(map_b);
        let NativeEvent::Navigation(navigation) = event else {
            unreachable!()
        };
        // Same application method as the live NativeEvent handler, after the
        // worker completion and before the first paint of the pending key.
        apply_native_navigation(&context, &mut queued, &navigation);
        let mut executions = 0;
        for command in build_launcher_frame(&context, queued, &actions).commands {
            apply(&mut launcher, command, &mut executions);
        }
        assert_eq!(executions, 0, "old Cancel cannot become new Activate");
        let root = launcher.frame().expect("old F8 retains A's Cancel meaning");
        assert!(root.action_panel.is_none());
        launcher.apply(UiCommand::ShowActions);
        let actions = launcher
            .frame()
            .expect("reopen Actions for genuinely fresh input");
        build_launcher_frame(&context, input(Vec::new()), &actions);
        let mut fresh = input(vec![key]);
        let mut native = NativeNavigationInput::default();
        native.record(&fresh.events, 0, ModifiersState::empty());
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        // Re-publication of an equal compiled map is not an input boundary.
        apply_native_navigation(&context, &mut fresh, &navigation);
        for command in build_launcher_frame(&context, fresh, &actions).commands {
            apply(&mut launcher, command, &mut executions);
        }
        assert_eq!(executions, 1, "fresh F8 uses B exactly once");
        let latest = launcher.frame().unwrap_or(actions);
        for command in build_launcher_frame(&context, input(Vec::new()), &latest).commands {
            apply(&mut launcher, command, &mut executions);
        }
        assert_eq!(executions, 1, "a repaint cannot replay activation");
    }

    #[test]
    fn remapped_alt_host_key_retires_only_its_exact_paired_text() {
        let context = create_launcher_context();
        let map_a = Arc::new(
            crate::navigation::CompiledNavigation::compile(
                crate::navigation::NavigationStyle::Default,
                r#"{"next":["Alt+J"]}"#,
            )
            .unwrap(),
        );
        let map_b = Arc::new(crate::navigation::CompiledNavigation::default());
        set_launcher_navigation(&context, map_a);
        let mut launcher = command_launcher();
        let actions = launcher.frame().unwrap();
        build_launcher_frame(&context, input(Vec::new()), &actions);
        let mut queued = input(vec![
            egui::Event::Key {
                key: egui::Key::J,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    alt: true,
                    ..Default::default()
                },
            },
            egui::Event::Text("j".into()),
            egui::Event::Text("suffix".into()),
        ]);
        let mut native = NativeNavigationInput::default();
        native.record(&queued.events, 0, ModifiersState::ALT);
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        apply_native_navigation(&context, &mut queued, &map_b);
        let mut executions = 0;
        let prefix = build_launcher_frame(&context, queued, &actions);
        for command in prefix.commands {
            apply(&mut launcher, command, &mut executions);
        }
        let acknowledged = launcher.frame().unwrap();
        for command in build_launcher_frame(&context, input(Vec::new()), &acknowledged).commands {
            apply(&mut launcher, command, &mut executions);
        }
        let updated = launcher.frame().unwrap();
        assert_eq!(updated.action_panel.as_ref().unwrap().query(), "suffix");
        assert_eq!(executions, 0);
    }

    #[test]
    fn navigation_reload_preserves_receipted_text_paste_ime_and_pointer_tail() {
        let context = create_launcher_context();
        let mut launcher = command_launcher();
        let actions = launcher.frame().unwrap();
        build_launcher_frame(&context, input(Vec::new()), &actions);
        let pointer = egui::pos2(5.0, 5.0);
        let events = vec![
            egui::Event::Key {
                key: egui::Key::ArrowDown,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            // A real ArrowDown ingress has no Text. The independently typed x
            // arrives with its own Key, so provenance cannot pair it to Down.
            egui::Event::Key {
                key: egui::Key::X,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Text("x".into()),
            egui::Event::Paste("y".into()),
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Commit("z".into())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
            egui::Event::PointerMoved(pointer),
        ];
        let mut native = NativeNavigationInput::default();
        native.record(&events, 0, ModifiersState::empty());
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        let prefix = build_launcher_frame(&context, input(events), &actions);
        assert!(
            has_action_input(&context),
            "the actual semantic key splits a receipt tail"
        );
        let map_b = Arc::new(
            crate::navigation::CompiledNavigation::compile(
                crate::navigation::NavigationStyle::Default,
                r#"{"activate":["F8"]}"#,
            )
            .unwrap(),
        );
        let mut queued = input(Vec::new());
        apply_native_navigation(&context, &mut queued, &map_b);
        let mut executions = 0;
        for command in prefix.commands {
            apply(&mut launcher, command, &mut executions);
        }
        let acknowledged = launcher.frame().unwrap();
        for command in build_launcher_frame(&context, queued, &acknowledged).commands {
            apply(&mut launcher, command, &mut executions);
        }
        let updated = launcher.frame().unwrap();
        assert_eq!(updated.action_panel.as_ref().unwrap().query(), "xyz");
        assert_eq!(context.input(|input| input.pointer.hover_pos()), Some(pointer));
        assert_eq!(executions, 0);
    }

    #[test]
    fn scope_close_transfers_old_map_f8_without_reinterpreting_it_as_activation() {
        let context = create_launcher_context();
        let map_a = Arc::new(
            crate::navigation::CompiledNavigation::compile(
                crate::navigation::NavigationStyle::Default,
                r#"{"cancel":["F8"]}"#,
            )
            .unwrap(),
        );
        let map_b = Arc::new(
            crate::navigation::CompiledNavigation::compile(
                crate::navigation::NavigationStyle::Default,
                r#"{"activate":["F8"]}"#,
            )
            .unwrap(),
        );
        set_launcher_navigation(&context, map_a);
        let mut launcher = command_launcher();
        let actions = launcher.frame().unwrap();
        let rows = actions.rows.to_vec();
        launcher.apply(UiCommand::ActionBack);
        launcher.apply(UiCommand::SetQuery("stable".into()));
        let generation = crikey_core::Generation::from_raw(2);
        launcher.begin_generation(generation);
        launcher.set_root_presentation(
            generation,
            vec![crate::ScopeChoice {
                identity: crate::ScopeIdentity {
                    owner: crikey_core::PluginId("native-capture".into()),
                    id: crikey_core::result_presentation::ScopeId("local".into()),
                    source: crate::PublicationIdentity::Suggestion {
                        generation,
                        producer: 1,
                    },
                },
                label: "Local".into(),
            }],
            Vec::new(),
            Vec::new(),
        );
        launcher.publish(generation, rows.clone(), false);
        let root = launcher.frame().unwrap();
        build_launcher_frame(&context, input(Vec::new()), &root);
        let opened = build_launcher_frame(
            &context,
            input(vec![egui::Event::Key {
                key: egui::Key::ArrowDown,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    alt: true,
                    ..Default::default()
                },
            }]),
            &root,
        );
        assert!(egui_popup_open(&context), "actual Alt+Down opens the scope popup");
        let mut executions = 0;
        for command in opened.commands {
            apply(&mut launcher, command, &mut executions);
        }
        let root = launcher.frame().unwrap_or(root);
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut queued = input(vec![key(egui::Key::Escape), key(egui::Key::F8)]);
        let mut native = NativeNavigationInput::default();
        native.record(&queued.events, 0, ModifiersState::empty());
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        apply_native_navigation(&context, &mut queued, &map_b);
        let closed = build_launcher_frame(&context, queued, &root);
        assert!(!egui_popup_open(&context));
        assert!(
            has_action_input(&context),
            "the popup transfers a real receipt suffix"
        );
        for command in closed.commands {
            apply(&mut launcher, command, &mut executions);
        }
        let acknowledged = launcher.frame().unwrap_or(root);
        let resumed = build_launcher_frame(&context, input(Vec::new()), &acknowledged);
        let effects =
            crate::standard_view::tests::apply_standard_frame_commands(&mut launcher, resumed.commands);
        assert_eq!(
            effects,
            [crate::UiEffect::Query(String::new())],
            "A's Cancel clears the nonempty root query rather than executing under B"
        );
        assert_eq!(
            executions, 0,
            "F8 admitted under A cannot execute after popup closure"
        );
        let cancelled = launcher
            .frame()
            .expect("query cancellation keeps the root visible");
        assert_eq!(cancelled.query, "");
        // Consume Cancel's actual Query effect by publishing the fresh empty
        // query generation before admitting the next native key.
        let generation = crikey_core::Generation::from_raw(3);
        launcher.begin_generation(generation);
        launcher.publish(generation, rows, false);
        let fresh = launcher.frame().unwrap();
        build_launcher_frame(&context, input(Vec::new()), &fresh);
        let mut raw = input(vec![key(egui::Key::F8)]);
        let mut native = NativeNavigationInput::default();
        native.record(&raw.events, 0, ModifiersState::empty());
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        apply_native_navigation(&context, &mut raw, &map_b);
        for command in build_launcher_frame(&context, raw, &fresh).commands {
            apply(&mut launcher, command, &mut executions);
        }
        assert_eq!(executions, 1, "fresh F8 uses B exactly once");
    }

    #[test]
    fn collection_query_transition_keeps_each_keys_admitting_navigation_map() {
        use crikey_core::structured_view::*;
        let context = create_launcher_context();
        let map_a = Arc::new(
            crate::navigation::CompiledNavigation::compile(
                crate::navigation::NavigationStyle::Default,
                r#"{"next":["F8"]}"#,
            )
            .unwrap(),
        );
        let map_b = Arc::new(
            crate::navigation::CompiledNavigation::compile(
                crate::navigation::NavigationStyle::Default,
                r#"{"activate":["F8"]}"#,
            )
            .unwrap(),
        );
        set_launcher_navigation(&context, map_a);
        let mut launcher = crate::LauncherViewModel::new();
        launcher.activate();
        let descriptor = crate::standard_view::tests::descriptor(3);
        let owner = descriptor.definitions[0].item.plugin_id.clone();
        let request = launcher
            .open_standard_route(
                owner.clone(),
                7,
                StructuredRouteOutcome::Push(RouteId("grid".into())),
            )
            .unwrap();
        assert!(launcher.publish_standard_view(
            owner,
            7,
            ViewReply {
                context: ViewExecutionContext {
                    route: request.route,
                    session: request.session,
                    revision: std::num::NonZeroU64::new(11).unwrap(),
                },
                descriptor,
            }
        ));
        let collection = launcher.frame().unwrap();
        build_launcher_frame(&context, input(Vec::new()), &collection);
        let mut queued = input(vec![
            egui::Event::Text("Item".into()),
            egui::Event::Key {
                key: egui::Key::F8,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let mut native = NativeNavigationInput::default();
        native.record(&queued.events, 1, ModifiersState::empty());
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        apply_native_navigation(&context, &mut queued, &map_b);
        let prefix = build_launcher_frame(&context, queued, &collection);
        let mut effects =
            crate::standard_view::tests::apply_standard_frame_commands(&mut launcher, prefix.commands);
        let updated = launcher.frame().unwrap();
        assert_eq!(
            updated.query, "Item",
            "the genuine collection editor prefix survives"
        );
        let tail = build_launcher_frame(&context, input(Vec::new()), &updated);
        effects.extend(crate::standard_view::tests::apply_standard_frame_commands(
            &mut launcher,
            tail.commands,
        ));
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, crate::UiEffect::ExecuteStandard { .. })),
            "the editor/collection ownership transition cannot turn A's Next into B's Activate"
        );
    }

    #[test]
    fn native_space_shortcut_capture_reaches_edit_draft() {
        for target in ["launcher.activation-hotkey", "command-key"] {
            for key in [Key::Character(" "), Key::Named(NamedKey::Space)] {
                let mut model = crate::LauncherViewModel::new();
                model.activate();
                model.apply(UiCommand::BeginShortcutCapture(target.into()));
                let command =
                    native_shortcut_capture(key, ModifiersState::CONTROL | ModifiersState::ALT, target);
                assert!(
                    matches!(&command, UiCommand::RecordShortcut(chord) if chord == "Ctrl+Alt+Space"),
                    "native Space must produce a canonical recorded chord: {command:?}"
                );
                assert!(model.apply(command).is_none(), "recording must not execute");
                assert_eq!(model.shortcut_capture(), None);
                let frame = model.frame().expect("recorded shortcut draft");
                assert!(frame.setting_edits.iter().any(|edit| {
                    edit.key == format!("capture:{target}")
                        && edit.value == "Ctrl+Alt+Space"
                        && edit.status == crate::SettingEditStatus::Saved
                }));
            }
        }
    }
}

fn egui_popup_open(context: &egui::Context) -> bool {
    context.memory(|memory| {
        memory.any_popup_open()
            || memory
                .layer_ids()
                .any(|layer| layer.order == egui::Order::Foreground && memory.areas().is_visible(&layer))
    })
}

// Native semantic keys are not forwarded to egui, so they must retire a
// renderer-owned first click before the synchronous host callback can publish.
fn prepare_native_key_command(context: &egui::Context, command: Option<UiCommand>) -> Option<UiCommand> {
    if command.is_some() {
        standard_render::clear_pointer_gesture(context);
    }
    command
}

pub(super) fn translate_keyboard(
    logical_key: Key<&str>,
    state: ElementState,
    modifiers: ModifiersState,
    model: Option<&ViewModel>,
    popup_open: bool,
    navigation: &crate::navigation::CompiledNavigation,
    owner: crate::navigation::NavigationOwner,
) -> Option<UiCommand> {
    if state != ElementState::Pressed {
        return None;
    }
    // Native menus and combo popups own Escape before host Back/Settings.
    // Read egui's existing popup/layer ownership, never a navigation mirror.
    if popup_open {
        return None;
    }
    if let Some(target) = model
        .and_then(|model| model.settings_focus.as_deref())
        .and_then(|focus| focus.strip_prefix("record:"))
    {
        return Some(native_shortcut_capture(logical_key, modifiers, target));
    }
    if model.is_some_and(|model| model.action_panel.is_some() || !model.navigation.recall.is_empty()) {
        return None;
    }
    translate_logical_key(logical_key, modifiers, model, navigation, owner)
}

fn translate_logical_key(
    logical_key: Key<&str>,
    modifiers: ModifiersState,
    model: Option<&ViewModel>,
    navigation: &crate::navigation::CompiledNavigation,
    owner: crate::navigation::NavigationOwner,
) -> Option<UiCommand> {
    if let Some(target) = model
        .and_then(|model| model.settings_focus.as_deref())
        .and_then(|focus| focus.strip_prefix("record:"))
    {
        return Some(native_shortcut_capture(logical_key, modifiers, target));
    }
    let command = if cfg!(target_os = "macos") {
        modifiers.super_key()
    } else {
        modifiers.control_key()
    };
    if matches!(logical_key, Key::Character(","))
        && command
        && !modifiers.alt_key()
        && !modifiers.shift_key()
        && model.is_none_or(|model| model.page.as_ref().is_none_or(|page| page.frame.web.is_none()))
        && model.is_none_or(|model| model.navigation.inline_arguments.is_none())
    {
        return Some(UiCommand::OpenSettings);
    }
    // While a page is open the plugin's surface owns the keyboard, exactly as
    // the settings surface does below: Enter presses the focused node, Tab
    // walks the page's focus ring, and typing goes into whatever field the
    // page has focused, so none of those may still drive the result list.
    //
    // Escape is the host's and is answered here rather than left to the frame.
    // Returning `Some` is what keeps it from reaching egui at all -- the
    // window loop forwards an event to `egui_winit` only when this returns
    // `None` -- so the page never sees the key that closes it and a plugin
    // cannot trap the user inside its own surface.
    if model.is_some_and(|model| model.page.is_some()) {
        return matches!(logical_key, Key::Named(NamedKey::Escape)).then_some(UiCommand::ClosePage);
    }
    // While the settings surface is open its editors own the keyboard: Enter
    // commits an edit and Tab walks between rows, so neither may still run a
    // result. Escape is the exception, because closing the surface is what it
    // means there.
    if model.is_some_and(|model| model.settings_open) {
        return matches!(logical_key, Key::Named(NamedKey::Escape)).then_some(UiCommand::Cancel);
    }
    if model.is_some_and(|model| model.navigation.inline_arguments.is_some()) {
        return None;
    }
    let key = native_navigation_key(logical_key)?;
    let modifiers = crikey_platform::Modifiers {
        ctrl: modifiers.control_key(),
        alt: modifiers.alt_key(),
        shift: modifiers.shift_key(),
        meta: modifiers.super_key(),
    };
    let chord = navigation_chord(navigation, key, modifiers)?;
    let model = model?;
    let action = navigation.resolve(chord, navigation_context(model, owner, false))?;
    navigation_command(action, model)
}

fn is_standard_collection(model: &ViewModel) -> bool {
    model.navigation.standard.as_ref().is_some_and(|surface| {
        matches!(
            surface.descriptor.view,
            crikey_core::structured_view::StandardView::List(_)
                | crikey_core::structured_view::StandardView::Grid(_)
        )
    })
}

fn collection_navigation_after_command(
    context: Option<&egui::Context>,
    model: Option<&ViewModel>,
    command: &UiCommand,
) {
    if model.is_some_and(is_standard_collection)
        && matches!(
            command,
            UiCommand::SelectNext
                | UiCommand::SelectPrevious
                | UiCommand::PageDown
                | UiCommand::PageUp
                | UiCommand::StandardHorizontal(_)
        )
    {
        if let Some(context) = context {
            context.data_mut(|data| data.insert_temp(query_edit_id().with("collection-navigation"), true));
        }
    }
}

fn record_collection_focus(context: &egui::Context, model: &ViewModel, response: &egui::Response) {
    if is_standard_collection(model) && response.has_focus() {
        context.data_mut(|data| {
            data.insert_temp(egui::Id::new("crikey-collection-widget-focus"), response.id);
            data.insert_temp(query_edit_id().with("collection-navigation"), true);
        });
    }
}

fn prepare_navigation_focus(context: &egui::Context, model: &ViewModel) {
    let scope_id = egui::Id::new("crikey-collection-focus-scope");
    let previous = context
        .data(|data| data.get_temp::<Option<(u64, Option<crate::ViewId>)>>(scope_id))
        .flatten();
    let covered = model.settings_open || model.page.is_some() || model.navigation.inline_arguments.is_some();
    let identity = if covered {
        None
    } else if is_standard_collection(model) {
        model.navigation.standard.as_ref().map(|surface| {
            (
                surface.context.session.logical_view.get(),
                model.navigation.focus_lifetime,
            )
        })
    } else if model.navigation.standard.is_none()
        && model.navigation.standard_route
        && model.navigation.standard_refresh_pending
    {
        // A pending publication is not a new editor lifetime. This identity
        // controls focus mode only; dispatch still requires the fresh session.
        previous.filter(|(_, lifetime)| *lifetime == model.navigation.focus_lifetime)
    } else {
        None
    };
    if identity != previous {
        context.data_mut(|data| {
            data.insert_temp(scope_id, identity);
            data.remove::<egui::Id>(egui::Id::new("crikey-collection-widget-focus"));
            data.insert_temp(query_edit_id().with("collection-navigation"), identity.is_some());
        });
    }
}

fn native_navigation_key(logical: Key<&str>) -> Option<&str> {
    Some(match logical {
        Key::Character(" ") => "Space",
        Key::Character(text) => text,
        Key::Named(NamedKey::ArrowUp) => "Up",
        Key::Named(NamedKey::ArrowDown) => "Down",
        Key::Named(NamedKey::ArrowLeft) => "Left",
        Key::Named(NamedKey::ArrowRight) => "Right",
        Key::Named(NamedKey::PageUp) => "PageUp",
        Key::Named(NamedKey::PageDown) => "PageDown",
        Key::Named(NamedKey::Enter) => "Enter",
        Key::Named(NamedKey::Escape) => "Escape",
        Key::Named(NamedKey::Tab) => "Tab",
        Key::Named(NamedKey::Space) => "Space",
        Key::Named(NamedKey::Home) => "Home",
        Key::Named(NamedKey::End) => "End",
        Key::Named(NamedKey::Backspace) => "Backspace",
        Key::Named(NamedKey::Delete) => "Delete",
        Key::Named(NamedKey::Insert) => "Insert",
        Key::Named(NamedKey::F1) => "F1",
        Key::Named(NamedKey::F2) => "F2",
        Key::Named(NamedKey::F3) => "F3",
        Key::Named(NamedKey::F4) => "F4",
        Key::Named(NamedKey::F5) => "F5",
        Key::Named(NamedKey::F6) => "F6",
        Key::Named(NamedKey::F7) => "F7",
        Key::Named(NamedKey::F8) => "F8",
        Key::Named(NamedKey::F9) => "F9",
        Key::Named(NamedKey::F10) => "F10",
        Key::Named(NamedKey::F11) => "F11",
        Key::Named(NamedKey::F12) => "F12",
        Key::Named(NamedKey::F13) => "F13",
        Key::Named(NamedKey::F14) => "F14",
        Key::Named(NamedKey::F15) => "F15",
        Key::Named(NamedKey::F16) => "F16",
        Key::Named(NamedKey::F17) => "F17",
        Key::Named(NamedKey::F18) => "F18",
        Key::Named(NamedKey::F19) => "F19",
        Key::Named(NamedKey::F20) => "F20",
        Key::Named(NamedKey::F21) => "F21",
        Key::Named(NamedKey::F22) => "F22",
        Key::Named(NamedKey::F23) => "F23",
        Key::Named(NamedKey::F24) => "F24",
        _ => return None,
    })
}

fn navigation_owner(
    context: &egui::Context,
    model: Option<&ViewModel>,
) -> crate::navigation::NavigationOwner {
    navigation_owner_for_focus(context, model, context.memory(|memory| memory.focused()))
}

fn navigation_owner_for_focus(
    context: &egui::Context,
    model: Option<&ViewModel>,
    focused: Option<egui::Id>,
) -> crate::navigation::NavigationOwner {
    use crate::navigation::NavigationOwner as O;
    if egui_popup_open(context) {
        return O::Popup;
    }

    let query = focused.is_some_and(|id| id == query_edit_id() || id == action_search_id());
    if model.is_some_and(|model| model.action_panel.is_some()) {
        return if query {
            O::Query
        } else if focused.is_some() {
            O::Editor
        } else {
            O::Host
        };
    }
    if model.is_some_and(is_standard_collection)
        && (focused.is_none()
            || focused == Some(query_edit_id())
            || focused
                == context
                    .data(|data| data.get_temp::<egui::Id>(egui::Id::new("crikey-collection-widget-focus"))))
        && context.data(|data| {
            data.get_temp::<bool>(query_edit_id().with("collection-navigation"))
                .unwrap_or(true)
        })
    {
        return O::Host;
    }
    if query {
        O::Query
    } else if focused.is_some() && !model.is_some_and(|model| model.preview.focused) {
        O::Editor
    } else {
        O::Host
    }
}
/// Replaces the immutable compiled navigation map; call only when preferences or held grabs change.
pub fn set_launcher_navigation(
    context: &egui::Context,
    navigation: Arc<crate::navigation::CompiledNavigation>,
) {
    context.data_mut(|data| data.insert_temp(navigation_id(), navigation));
}

fn query_edit_id() -> egui::Id {
    egui::Id::new("crikey-query")
}
fn action_search_id() -> egui::Id {
    egui::Id::new("crikey-action-search")
}
fn input_focus_id() -> egui::Id {
    egui::Id::new("crikey-input-batch-focus")
}

fn navigation_id() -> egui::Id {
    egui::Id::new("crikey-applied-navigation")
}

fn navigation_button(
    ui: &mut egui::Ui,
    model: &ViewModel,
    label: &str,
    action: crate::navigation::NavigationAction,
) -> egui::Response {
    let navigation = ui
        .ctx()
        .data(|data| data.get_temp::<Arc<crate::navigation::CompiledNavigation>>(navigation_id()))
        .expect("launcher context owns compiled navigation");
    let hint = contextual_navigation_hint(ui.ctx(), model, action, &navigation);
    let mut button = egui::Button::new(label);
    if let Some(hint) = hint {
        button = button.shortcut_text(hint);
    }
    ui.add(button)
}

fn draw_navigation_hint(ui: &mut egui::Ui, model: &ViewModel, action: crate::navigation::NavigationAction) {
    let navigation = ui
        .ctx()
        .data(|data| data.get_temp::<Arc<crate::navigation::CompiledNavigation>>(navigation_id()))
        .expect("launcher context owns compiled navigation");
    let hint = contextual_navigation_hint(ui.ctx(), model, action, &navigation);
    if let Some(hint) = hint {
        ui.add(egui::Label::new(egui::RichText::new(hint).small()).truncate())
            .on_hover_text(hint);
    }
}

fn contextual_navigation_hint<'a>(
    context: &egui::Context,
    model: &ViewModel,
    action: crate::navigation::NavigationAction,
    navigation: &'a crate::navigation::CompiledNavigation,
) -> Option<&'a str> {
    // Page and Settings teardown is host-reserved, not remapped navigation.
    // Their native dispatch and page adapter always use Escape.
    if action == crate::navigation::NavigationAction::Cancel && (model.settings_open || model.page.is_some())
    {
        return (!egui_popup_open(context)
            && model
                .settings_focus
                .as_deref()
                .is_none_or(|focus| !focus.starts_with("record:")))
        .then_some("Escape");
    }
    let route = navigation_context(model, navigation_owner(context, Some(model)), false);
    navigation.hints(action, route).next()
}

fn navigation_chord(
    navigation: &crate::navigation::CompiledNavigation,
    key: &str,
    modifiers: crikey_platform::Modifiers,
) -> Option<crikey_platform::Accelerator> {
    navigation
        .bindings()
        .iter()
        .find(|binding| {
            binding.chord.key().eq_ignore_ascii_case(key) && binding.chord.modifiers() == modifiers
        })
        .map(|binding| binding.chord)
}

fn navigation_context(
    model: &ViewModel,
    owner: crate::navigation::NavigationOwner,
    composing: bool,
) -> crate::navigation::NavigationContext {
    use crate::navigation::NavigationScope as S;
    let scope = if model.settings_open {
        S::Settings
    } else if model.page.is_some() {
        S::Page
    } else if model.action_panel.is_some() {
        S::Actions
    } else if !model.navigation.recall.is_empty() {
        S::Recall
    } else if model.preview.focused {
        S::Preview
    } else if model.navigation.standard.is_some() {
        S::Standard
    } else {
        S::Results
    };
    crate::navigation::NavigationContext {
        scope,
        owner,
        composing,
    }
}

fn navigation_command(action: crate::navigation::NavigationAction, model: &ViewModel) -> Option<UiCommand> {
    use crate::navigation::NavigationAction as A;
    Some(match action {
        A::Next => UiCommand::SelectNext,
        A::Previous
            if model.query.is_empty()
                && model.rows.is_empty()
                && model.navigation.recall.is_empty()
                && !model.navigation.can_go_back =>
        {
            UiCommand::RecallQuery
        }
        A::Previous => UiCommand::SelectPrevious,
        A::PageDown => UiCommand::PageDown,
        A::PageUp => UiCommand::PageUp,
        A::Complete => UiCommand::Complete,
        A::Activate if model.action_panel.is_some() => UiCommand::ActivateSelectedAction,
        A::Activate if model.navigation.standard.is_some() => return standard_render::primary_command(model),
        A::Activate => UiCommand::ExecuteDefault,
        A::Cancel if model.action_panel.is_some() => UiCommand::ActionBack,
        A::Cancel if model.preview.focused => UiCommand::LeavePreview,
        A::Cancel if model.page.is_some() => UiCommand::ClosePage,
        A::Cancel => UiCommand::Cancel,
        A::ShowActions => UiCommand::ShowActions,
        A::TogglePreview if model.preview.focused => UiCommand::LeavePreview,
        A::TogglePreview if model.preview.status.is_some() => UiCommand::FocusPreview,
        A::TogglePreview => return None,
        A::Left => UiCommand::StandardHorizontal(false),
        A::Right => UiCommand::StandardHorizontal(true),
    })
}

fn deferred_navigation_key(
    context: &egui::Context,
    key: egui::Key,
    modifiers: crikey_platform::Modifiers,
    model: &ViewModel,
    navigation: &crate::navigation::CompiledNavigation,
    owner: crate::navigation::NavigationOwner,
) -> Option<UiCommand> {
    if egui_popup_open(context) {
        return None;
    }
    let platform = modifiers;
    let mut native = ModifiersState::empty();
    native.set(ModifiersState::CONTROL, platform.ctrl);
    native.set(ModifiersState::ALT, platform.alt);
    native.set(ModifiersState::SHIFT, platform.shift);
    native.set(ModifiersState::SUPER, platform.meta);
    let name = match key {
        egui::Key::ArrowUp => "Up",
        egui::Key::ArrowDown => "Down",
        egui::Key::ArrowLeft => "Left",
        egui::Key::ArrowRight => "Right",
        other => other.name(),
    };
    let logical = match key {
        egui::Key::Escape => Key::Named(NamedKey::Escape),
        egui::Key::Comma => Key::Character(","),
        _ => Key::Character(name),
    };
    translate_logical_key(logical, native, Some(model), navigation, owner)
}

fn canvas_fill(colors: &theme::Palette, transparent: bool) -> egui::Color32 {
    if transparent {
        egui::Color32::TRANSPARENT
    } else {
        colors.canvas
    }
}

/// Raw events belong to the editor shown when they entered the native queue.
/// A synchronous host callback can replace it before the next egui pass.
fn retire_replaced_inline_input(
    previous: Option<&crate::InlineArguments>,
    next: Option<&crate::InlineArguments>,
    input: &mut RawInput,
) -> bool {
    let replaced = previous.is_some_and(|previous| {
        next.is_none_or(|next| {
            previous.revision != next.revision
                || previous.view != next.view
                || previous.generation != next.generation
                || previous.fingerprint != next.fingerprint
                || previous.executable != next.executable
                || previous.source != next.source
                || previous.view_context != next.view_context
                || previous.command != next.command
        })
    });
    if replaced {
        input.events.clear();
    }
    replaced
}

/// Borrows the native editor and its move-only output for one egui pass.
struct TypedInputPass<'a> {
    editor: &'a mut crate::typed_input::TypedEditor,
    submissions: &'a mut Vec<crate::TypedInputSubmission>,
    admit_input: bool,
}

#[cfg(test)]
mod scope_ingress_tests {
    use super::*;

    #[test]
    fn queued_password_paste_is_retired_before_replacement_public_command_accepts_input() {
        use crikey_core::structured_arguments::{
            ArgumentField, ArgumentSchema, ExecutableKey, FieldId, FieldKind, NonSecretValue, OwnedItem,
            StructuredValue,
        };
        use crikey_core::{CommandRef, Generation, ItemId, PluginId};
        fn text_position(shape: &egui::Shape, needle: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.text().contains(needle) => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| text_position(shape, needle)),
                _ => None,
            }
        }
        let owner = PluginId("typed.shortcuts".into());
        let schema = |private| {
            Arc::new(ArgumentSchema {
                fields: vec![ArgumentField {
                    id: FieldId("value".into()),
                    label: "Value".into(),
                    required: true,
                    placeholder: None,
                    validation_message: None,
                    kind: if private {
                        FieldKind::Password {
                            min_bytes: 1,
                            max_bytes: 64,
                        }
                    } else {
                        FieldKind::Text {
                            min_bytes: 1,
                            max_bytes: 64,
                            default: None,
                            multiline: false,
                        }
                    },
                }],
            })
        };
        let executable = |id: &str| ExecutableKey {
            target: OwnedItem {
                owner: owner.clone(),
                item: ItemId(id.into()),
            },
            action: None,
        };
        let source = crate::PublicationIdentity::Catalog {
            instance: 1,
            generation: Generation::ZERO,
            producer: 7,
            publication: 1,
        };
        let mut state = crate::LauncherViewModel::new();
        state.activate();
        state.begin_generation(Generation::from_raw(1));
        assert!(state.open_inline_arguments(
            1,
            executable("private"),
            schema(true),
            source.clone(),
            Some((
                CommandRef {
                    provider_id: owner.clone(),
                    command_id: "private".into()
                },
                1
            ))
        ));
        let old = state.frame().unwrap();
        let context = create_launcher_context();
        let mut editor = crate::typed_input::TypedEditor::default();
        let input = |events| RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(720.0, 540.0),
            )),
            focused: true,
            events,
            ..Default::default()
        };
        build_launcher_frame_with_transparency(
            &context,
            input(Vec::new()),
            &old,
            false,
            false,
            &mut editor,
            &mut Vec::new(),
        );
        context.memory_mut(|memory| memory.request_focus(egui::Id::new(("inline-password", 1u64, "value"))));
        let canary = "old-password-queued-canary";
        let mut queued = input(vec![egui::Event::Paste(canary.into())]);
        // The host drains an actual replacement typed-command transition while
        // raw paste is still queued, before the next renderer input pass.
        assert!(state.open_root_input(crate::RootInputScope::Clear));
        state.begin_generation(Generation::from_raw(2));
        assert!(state.open_inline_arguments(
            2,
            executable("public"),
            schema(false),
            source,
            Some((
                CommandRef {
                    provider_id: owner,
                    command_id: "public".into()
                },
                1
            ))
        ));
        let replacement = state.frame().unwrap();
        retire_replaced_inline_input(
            old.navigation.inline_arguments.as_ref(),
            replacement.navigation.inline_arguments.as_ref(),
            &mut queued,
        );
        editor.retire_unless(replacement.navigation.inline_arguments.as_ref());
        let mut submissions = Vec::new();
        let frame = build_launcher_frame_with_transparency(
            &context,
            queued,
            &replacement,
            false,
            false,
            &mut editor,
            &mut submissions,
        );
        assert!(submissions.is_empty());
        assert!(!frame
            .output
            .shapes
            .iter()
            .any(|shape| text_position(&shape.shape, canary).is_some()));
        for command in frame.commands {
            state.apply(command);
        }
        assert!(state.inline_arguments().unwrap().draft.values.is_empty());
        // Like NativeApplication, retain the accepted frame until the model
        // publishes another one. frame() is an edge-triggered drain, not a getter:
        // retiring a stale paste need not mutate the replacement model.
        let mut view = state.frame().unwrap_or(replacement);
        // Fresh input under the new owner still reaches the public draft and Run.
        context.memory_mut(|memory| memory.request_focus(egui::Id::new(("inline-text", 2u64, "value"))));
        let fresh = "fresh public value";
        let frame = build_launcher_frame_with_transparency(
            &context,
            input(vec![egui::Event::Text(fresh.into())]),
            &view,
            false,
            false,
            &mut editor,
            &mut submissions,
        );
        assert!(!frame
            .output
            .shapes
            .iter()
            .any(|shape| text_position(&shape.shape, canary).is_some()));
        for command in frame.commands {
            state.apply(command);
        }
        assert_eq!(
            state
                .inline_arguments()
                .unwrap()
                .draft
                .values
                .get(&FieldId("value".into())),
            Some(&NonSecretValue::Text(fresh.into()))
        );
        let run = frame
            .output
            .shapes
            .iter()
            .find_map(|shape| text_position(&shape.shape, "Run command"))
            .unwrap();
        let mut enter = input(vec![
            egui::Event::PointerMoved(run),
            egui::Event::PointerButton {
                pos: run,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: run,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        // A newly published draft is the same editor but a different frame.
        // Its raw Run click must survive the real accepted-frame helper.
        let current = state.frame().expect("fresh public draft publishes a frame");
        retire_replaced_inline_input(
            view.navigation.inline_arguments.as_ref(),
            current.navigation.inline_arguments.as_ref(),
            &mut enter,
        );
        view = current;
        build_launcher_frame_with_transparency(
            &context,
            enter,
            &view,
            false,
            false,
            &mut editor,
            &mut submissions,
        );
        assert_eq!(submissions.len(), 1);
        assert!(matches!(
            submissions[0].values.0.get(&FieldId("value".into())),
            Some(StructuredValue::NonSecret(NonSecretValue::Text(value))) if value.as_str() == fresh
        ));
    }

    #[test]
    fn native_scoped_password_paste_keeps_batch_start_ownership_when_mouse_opens_scope() {
        use crikey_core::structured_arguments::{
            ArgumentField, ArgumentSchema, ExecutableKey, FieldId, FieldKind, NonSecretValue, OwnedItem,
            StructuredValue,
        };
        use crikey_core::{Generation, ItemId, PluginId};

        fn text_position(frame: &NativeUiFrame, needle: &str, exact: bool) -> Option<egui::Pos2> {
            fn find(shape: &egui::Shape, needle: &str, exact: bool) -> Option<egui::Pos2> {
                match shape {
                    egui::Shape::Text(text)
                        if if exact {
                            text.galley.text() == needle
                        } else {
                            text.galley.text().contains(needle)
                        } =>
                    {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, needle, exact)),
                    _ => None,
                }
            }
            frame
                .output
                .shapes
                .iter()
                .find_map(|shape| find(&shape.shape, needle, exact))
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

        let owner = PluginId("scoped.typed".into());
        let target = OwnedItem {
            owner: owner.clone(),
            item: ItemId("typed".into()),
        };
        let row = crate::ResultRow {
            target: crate::ActionTarget::Result {
                owner: owner.clone(),
                item: target.item.clone(),
            },
            source: Some(crate::ResultSource {
                owner: owner.clone(),
                item: target.item.clone(),
                kind: crate::ResultSourceKind::Ordinary,
            }),
            command_state: None,
            label: "Scoped typed result".into(),
            description: String::new(),
            deferred_preview: None,
            icon_reference: None,
            icon: None,
            category: "command".into(),
            plugin_name: owner.0.clone(),
            highlights: Vec::new(),
            argument_hint: None,
            status: None,
            default_action: None,
            alternate_actions: Vec::new(),
        };
        let first = Generation::from_raw(1);
        let generation = Generation::from_raw(2);
        let scope = crate::ScopeChoice {
            identity: crate::ScopeIdentity {
                owner: owner.clone(),
                id: crikey_core::result_presentation::ScopeId("local".into()),
                source: crate::PublicationIdentity::Suggestion {
                    generation: first,
                    producer: 7,
                },
            },
            label: "Local typed commands".into(),
        };
        let mut state = crate::LauncherViewModel::new();
        state.activate();
        state.apply(UiCommand::SetQuery("typed scoped".into()));
        state.begin_generation(first);
        state.set_root_presentation(first, vec![scope.clone()], Vec::new(), vec![target.clone()]);
        state.publish(first, vec![row.clone()], false);
        assert!(
            matches!(state.apply(UiCommand::SetScope(Some(scope.identity.clone()))),
            Some(crate::UiEffect::Query(query)) if query == "typed scoped")
        );
        state.begin_generation(generation);
        state.set_root_presentation(generation, vec![scope.clone()], Vec::new(), vec![target.clone()]);
        state.publish(generation, vec![row], false);
        assert!(matches!(state.apply(UiCommand::ActivateActionless {
            target: crate::ActionTarget::Result { owner: owner.clone(), item: target.item.clone() },
        }), Some(crate::UiEffect::ExecuteActionless {
            owner: admitted_owner, item, generation: admitted_generation, ..
        }) if admitted_owner == owner && item == target.item && admitted_generation == generation));
        let schema = Arc::new(ArgumentSchema {
            fields: vec![
                ArgumentField {
                    id: FieldId("username".into()),
                    label: "Username".into(),
                    required: true,
                    placeholder: None,
                    validation_message: None,
                    kind: FieldKind::Text {
                        min_bytes: 1,
                        max_bytes: 32,
                        default: Some("ready".into()),
                        multiline: false,
                    },
                },
                ArgumentField {
                    id: FieldId("password".into()),
                    label: "Password".into(),
                    required: true,
                    placeholder: None,
                    validation_message: None,
                    kind: FieldKind::Password {
                        min_bytes: 1,
                        max_bytes: 64,
                    },
                },
            ],
        });
        assert!(state.open_inline_arguments(
            1,
            ExecutableKey { target, action: None },
            schema.clone(),
            crate::PublicationIdentity::Suggestion {
                generation,
                producer: 7
            },
            None,
        ));
        let canary = "scope-private-canary";
        let context = create_launcher_context();
        context.options_mut(|options| options.max_passes = 1.try_into().unwrap());
        let mut editor = crate::typed_input::TypedEditor::default();
        let mut view = state.frame().unwrap();
        let mut draw = |state: &mut crate::LauncherViewModel, events| {
            let input = RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 540.0),
                )),
                focused: true,
                events,
                ..Default::default()
            };
            let mut submissions = Vec::new();
            let mut frame = build_launcher_frame_with_transparency(
                &context,
                input,
                &view,
                false,
                false,
                &mut editor,
                &mut submissions,
            );
            assert!(text_position(&frame, canary, false).is_none());
            assert!(text_position(&frame, "ignored-paste", false).is_none());
            assert!(!format!("{:?}", frame.commands).contains(canary));
            for command in frame.commands.drain(..) {
                assert!(!matches!(command, UiCommand::Cancel | UiCommand::SetScope(_)));
                assert!(state.apply(command).is_none());
            }
            if let Some(next) = state.frame() {
                view = next;
            }
            (frame, submissions)
        };

        let (initial, submissions) = draw(&mut state, Vec::new());
        assert!(submissions.is_empty());
        draw(
            &mut state,
            click(text_position(&initial, "Enter password", true).unwrap()),
        );
        assert_eq!(
            context.memory(|memory| memory.focused()),
            Some(egui::Id::new(("inline-password", 1u64, "password")))
        );
        let mut events = vec![egui::Event::Paste(canary.into())];
        events.extend(click(
            text_position(&initial, "Local typed commands", true).unwrap(),
        ));
        // The outer Scope widget draws before the editor: its live popup
        // cannot steal the private prefix, but owns keys after the click.
        events.push(egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        });
        let (opening, submissions) = draw(&mut state, events);
        assert!(submissions.is_empty());
        assert!(context.memory(|memory| memory.any_popup_open()));
        assert!(opening.output.platform_output.ime.is_none());
        assert_eq!(state.selected_scope(), Some(&scope.identity));
        assert!(state.admits_root_generation(generation));
        let (popup, _) = draw(&mut state, Vec::new());
        assert!(context.memory(|memory| memory.any_popup_open()));
        assert!(text_position(&popup, "All", true).is_some());
        assert!(text_position(&popup, "••••••••", true).is_some());

        // The inverse batch starts with the popup owning input: this paste
        // must not append to the private value retained from the prefix above.
        let (blocked, submissions) = draw(&mut state, vec![egui::Event::Paste("ignored-paste".into())]);
        assert!(submissions.is_empty());
        assert!(context.memory(|memory| memory.any_popup_open()));
        assert!(blocked.output.platform_output.ime.is_none());
        assert_eq!(state.selected_scope(), Some(&scope.identity));
        let (closed, submissions) = draw(
            &mut state,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(submissions.is_empty());
        assert!(!context.memory(|memory| memory.any_popup_open()));
        assert!(state.inline_arguments().is_some());
        assert!(text_position(&closed, "••••••••", true).is_some());
        assert_eq!(state.selected_scope(), Some(&scope.identity));
        assert!(state.admits_root_generation(generation));

        let (_, mut submissions) = draw(
            &mut state,
            click(text_position(&closed, "Run command", true).unwrap()),
        );
        let submission = submissions
            .pop()
            .expect("real Run button submits the retained private value");
        assert!(submissions.is_empty());
        assert!(state.accepts_typed_draft(
            submission.revision,
            submission.draft_revision,
            submission.view,
            submission.generation
        ));
        assert!(schema.validate_values(&submission.values).is_ok());
        assert!(matches!(submission.values.0.get(&FieldId("password".into())),
            Some(StructuredValue::Password(password)) if password.expose_plaintext() == canary));
        let draft = &state.inline_arguments().unwrap().draft.values;
        assert_eq!(
            draft.get(&FieldId("username".into())),
            Some(&NonSecretValue::Text("ready".into()))
        );
        assert_eq!(draft.len(), 1);
    }

    #[test]
    fn native_scope_chord_preserves_plain_tab_query_completion() {
        for available in [false, true] {
            let mut state = crate::LauncherViewModel::new();
            state.activate();
            state.apply(UiCommand::SetQuery("scope".into()));
            let generation = crikey_core::Generation::from_raw(1);
            let identity = crate::ScopeIdentity {
                owner: crikey_core::PluginId("scope.owner".into()),
                id: crikey_core::result_presentation::ScopeId("private".into()),
                source: crate::PublicationIdentity::Suggestion {
                    generation,
                    producer: 1,
                },
            };
            let mut restoration = state.navigation_restoration();
            restoration.scope = Some(identity.clone());
            state.restore_navigation_state(restoration);
            state.begin_generation(generation);
            state.set_root_presentation(
                generation,
                if available {
                    vec![crate::ScopeChoice {
                        identity,
                        label: "Private".into(),
                    }]
                } else {
                    Vec::new()
                },
                Vec::new(),
                Vec::new(),
            );
            let frame = state.frame().unwrap();
            assert!(translate_logical_key(
                Key::Named(NamedKey::ArrowDown),
                ModifiersState::ALT,
                Some(&frame),
                &crate::navigation::CompiledNavigation::default(),
                crate::navigation::NavigationOwner::Query,
            )
            .is_none());
            let context = create_launcher_context();
            assert!(defer_scope_key(
                &context,
                Key::Named(NamedKey::ArrowDown),
                ModifiersState::ALT,
                Some(&frame)
            ));
            assert!(defer_scope_key(
                &context,
                Key::Named(NamedKey::ArrowDown),
                ModifiersState::empty(),
                Some(&frame)
            ));
            assert!(defer_scope_key(
                &context,
                Key::Named(NamedKey::Enter),
                ModifiersState::empty(),
                Some(&frame)
            ));
            assert!(matches!(
                translate_logical_key(
                    Key::Named(NamedKey::Tab),
                    ModifiersState::empty(),
                    Some(&frame),
                    &crate::navigation::CompiledNavigation::default(),
                    crate::navigation::NavigationOwner::Query,
                ),
                Some(UiCommand::Complete)
            ));
        }
    }
}

fn scope_shortcut(key: Key<&str>, modifiers: ModifiersState, model: Option<&ViewModel>) -> bool {
    matches!(key, Key::Named(NamedKey::ArrowDown))
        && modifiers == ModifiersState::ALT
        && model.is_some_and(|model| {
            !model.settings_open
                && model.page.is_none()
                && model.action_panel.is_none()
                && model.navigation.inline_arguments.is_none()
                && (!model.navigation.scopes.is_empty() || model.navigation.selected_scope.is_some())
        })
}

/// Latch ingress before redraw, so arrows queued after Alt+Down cannot still
/// become list commands while the popup's opening key waits in egui input.
fn scope_navigation_free(
    context: &egui::Context,
    model: &ViewModel,
    modifiers: crikey_platform::Modifiers,
    owner: crate::navigation::NavigationOwner,
) -> bool {
    if modifiers.ctrl || !modifiers.alt || modifiers.shift || modifiers.meta {
        return false;
    }
    let navigation = context.data(|data| {
        data.get_temp::<Arc<crate::navigation::CompiledNavigation>>(navigation_id())
            .expect("launcher context owns compiled navigation")
    });
    scope_navigation_free_for_map(model, modifiers, owner, &navigation)
}

fn scope_navigation_free_for_map(
    model: &ViewModel,
    modifiers: crikey_platform::Modifiers,
    owner: crate::navigation::NavigationOwner,
    navigation: &crate::navigation::CompiledNavigation,
) -> bool {
    if modifiers.ctrl || !modifiers.alt || modifiers.shift || modifiers.meta {
        return false;
    }
    navigation_chord(navigation, "Down", modifiers).is_none_or(|chord| {
        navigation
            .resolve(chord, navigation_context(model, owner, false))
            .is_none()
    })
}

fn scope_opening_key(
    context: &egui::Context,
    model: &ViewModel,
    event: &egui::Event,
    exact: Option<crikey_platform::Modifiers>,
    owner: crate::navigation::NavigationOwner,
    navigation: Option<&crate::navigation::CompiledNavigation>,
) -> bool {
    let egui::Event::Key {
        key: egui::Key::ArrowDown,
        modifiers,
        pressed: true,
        ..
    } = event
    else {
        return false;
    };
    let modifiers = exact.unwrap_or_else(|| action_render::egui_navigation_modifiers(*modifiers));
    scope_shortcut(Key::Named(NamedKey::ArrowDown), ModifiersState::ALT, Some(model))
        && navigation.map_or_else(
            || scope_navigation_free(context, model, modifiers, owner),
            |navigation| scope_navigation_free_for_map(model, modifiers, owner, navigation),
        )
}

fn scope_opening_event(
    context: &egui::Context,
    model: &ViewModel,
    index: usize,
    event: &egui::Event,
) -> bool {
    let exact = context.data_mut(|data| {
        data.get_temp_mut_or_default::<NativeNavigationInput>(native_navigation_input_id())
            .0
            .iter()
            .find(|entry| entry.0 == index)
            .map(|entry| entry.1.clone())
    });
    let focus = context
        .data(|data| data.get_temp::<Option<egui::Id>>(input_focus_id()))
        .unwrap_or_else(|| context.memory(|memory| memory.focused()));
    scope_opening_key(
        context,
        model,
        event,
        exact.as_ref().map(|key| key.modifiers),
        navigation_owner_for_focus(context, Some(model), focus),
        exact.as_ref().and_then(|key| key.navigation.as_deref()),
    )
}

fn defer_scope_key(
    context: &egui::Context,
    key: Key<&str>,
    modifiers: ModifiersState,
    model: Option<&ViewModel>,
) -> bool {
    if scope_shortcut(key, modifiers, model)
        && model.is_some_and(|model| {
            scope_navigation_free(
                context,
                model,
                crikey_platform::Modifiers {
                    ctrl: modifiers.control_key(),
                    alt: modifiers.alt_key(),
                    shift: modifiers.shift_key(),
                    meta: modifiers.super_key(),
                },
                navigation_owner(context, Some(model)),
            )
        })
    {
        context.data_mut(|data| data.insert_temp(scope_picker_id(), 0usize));
    }
    scope_owns_keyboard(context)
}

fn scope_picker_id() -> egui::Id {
    egui::Id::new("crikey-scope-picker")
}

fn scope_owns_keyboard(context: &egui::Context) -> bool {
    let (cursor, id) = context.data(|data| {
        (
            data.get_temp::<usize>(scope_picker_id()),
            data.get_temp::<egui::Id>(scope_picker_id()),
        )
    });
    cursor.is_some() || id.is_some_and(|id| egui::ComboBox::is_open(context, id))
}

#[derive(Clone, Copy)]
struct ScopeInputClose {
    continuation: Option<u64>,
}

/// Alt+Down enters the real scope popup; plain Tab remains query completion.
/// Keep its keyboard cursor separate from the selected, owner-qualified scope.
fn scope_keyboard(
    context: &egui::Context,
    model: &ViewModel,
    commands: &mut Vec<UiCommand>,
) -> Option<ScopeInputClose> {
    let mut return_query_focus = false;
    let mut continuation = None;
    let visible = !model.settings_open
        && model.page.is_none()
        && (!model.navigation.scopes.is_empty() || model.navigation.selected_scope.is_some());
    let enabled = visible && model.action_panel.is_none() && model.navigation.inline_arguments.is_none();
    let id = context.data(|data| data.get_temp::<egui::Id>(scope_picker_id()));
    let mut cursor = context.data(|data| data.get_temp::<usize>(scope_picker_id()));
    if !enabled {
        // Typed fields disable query keyboard ingress, not the visible mouse
        // picker. Its popup still owns input until the user actually closes it.
        if !visible && id.is_some_and(|id| egui::ComboBox::is_open(context, id)) {
            context.memory_mut(|memory| memory.close_popup());
        }
        cursor = None;
    } else if id.is_some_and(|id| !egui::ComboBox::is_open(context, id)) {
        cursor = None;
    }
    let composing = context.data(|data| {
        data.get_temp::<bool>(egui::Id::new("crikey-action-ime"))
            .unwrap_or(false)
    }) || context.input(|input| {
        input
            .events
            .iter()
            .any(|event| matches!(event, egui::Event::Ime(_)))
    });
    let focus = context
        .data(|data| data.get_temp::<Option<egui::Id>>(input_focus_id()))
        .unwrap_or_else(|| context.memory(|memory| memory.focused()));
    let owner = navigation_owner_for_focus(context, Some(model), focus);
    let enter = if enabled && !composing {
        let mut events = context.input_mut(|input| std::mem::take(&mut input.events));
        let mut enter = false;
        route_native_input(context, &mut events, |event, exact| {
            let shortcut = scope_opening_key(
                context,
                model,
                event,
                exact.as_ref().map(|key| key.modifiers),
                owner,
                exact.as_ref().and_then(|key| key.navigation.as_deref()),
            );
            enter |= shortcut;
            !shortcut
        });
        context.input_mut(|input| input.events = events);
        enter
    } else {
        false
    };
    if enter {
        cursor = Some(
            model
                .navigation
                .scopes
                .iter()
                .position(|choice| Some(&choice.identity) == model.navigation.selected_scope.as_ref())
                .map_or(0, |index| index + 1),
        );
        if let Some(id) = id {
            context.memory_mut(|memory| {
                memory.request_focus(id);
                memory.open_popup(id.with("popup"));
            });
        }
    }
    if let Some(mut index) = cursor {
        index = index.min(model.navigation.scopes.len());
        let mut close = false;
        let mut retained = 0;
        let mut suffix_start = None;
        let mut events = context.input_mut(|input| std::mem::take(&mut input.events));
        retain_native_input(context, &mut events, |event, exact| {
            let keep = (|| {
                if close {
                    return true;
                }
                let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                else {
                    return true;
                };
                if exact.map_or(!modifiers.matches_exact(egui::Modifiers::NONE), |modifiers| {
                    modifiers.ctrl || modifiers.alt || modifiers.shift || modifiers.meta
                }) {
                    // This is a host popup, not a document editor. Do not let
                    // egui reinterpret a lossy modified key as plain selection.
                    return !matches!(
                        key,
                        egui::Key::ArrowDown | egui::Key::ArrowUp | egui::Key::Enter | egui::Key::Escape
                    );
                }
                match key {
                    egui::Key::ArrowDown => index = (index + 1).min(model.navigation.scopes.len()),
                    egui::Key::ArrowUp => index = index.saturating_sub(1),
                    egui::Key::Enter => {
                        commands.push(UiCommand::SetScope(
                            index
                                .checked_sub(1)
                                .map(|index| model.navigation.scopes[index].identity.clone()),
                        ));
                        close = true;
                    }
                    egui::Key::Escape => close = true,
                    _ => return true,
                }
                false
            })();
            if close && suffix_start.is_none() {
                suffix_start = Some(retained);
            }
            retained += usize::from(keep);
            keep
        });
        if let Some(start) = suffix_start.filter(|start| *start < events.len()) {
            let mut suffix = events.split_off(start);
            let mut native = context.data_mut(|data| {
                data.get_temp_mut_or_default::<NativeNavigationInput>(native_navigation_input_id())
                    .tail(start, start)
            });
            native.retain_events(&mut suffix, |event, exact| {
                let egui::Event::Key {
                    key: egui::Key::Enter | egui::Key::Escape | egui::Key::ArrowUp | egui::Key::ArrowDown,
                    modifiers,
                    pressed: true,
                    ..
                } = event
                else {
                    return true;
                };
                let modifiers = exact.map_or_else(
                    || action_render::egui_navigation_modifiers(*modifiers),
                    |key| key.modifiers,
                );
                // Additional popup-control presses remain popup-owned; text,
                // editor keys, IME and releases transfer through the real receipt.
                modifiers.ctrl || modifiers.alt || modifiers.shift || modifiers.meta
            });
            if !suffix.is_empty() {
                continuation = Some(queue_action_tail(context, model, suffix, native, false));
                commands.push(UiCommand::UserActivity);
            }
        }
        context.input_mut(|input| input.events = events);
        if close {
            context.memory_mut(|memory| memory.close_popup());
            return_query_focus = true;
            cursor = None;
        } else {
            cursor = Some(index);
        }
    }
    context.data_mut(|data| {
        data.remove::<usize>(scope_picker_id());
        if let Some(index) = cursor {
            data.insert_temp(scope_picker_id(), index);
        }
    });
    return_query_focus.then_some(ScopeInputClose { continuation })
}

fn draw_launcher(
    context: &egui::Context,
    model: &ViewModel,
    commands: &mut Vec<UiCommand>,
    transparent: bool,
    typed: TypedInputPass<'_>,
    native_web_input: bool,
) -> Option<ScopeInputClose> {
    let appearance = resolved_appearance(context);
    let colors = &appearance.palette;
    prepare_navigation_focus(context, model);
    // Admit the query prefix before transferring input to the real popup.
    let mut scope_tail =
        if context.memory(|memory| memory.focused() == Some(query_edit_id())) && !egui_popup_open(context) {
            let mut events = context.input_mut(|input| std::mem::take(&mut input.events));
            let boundary = events
                .iter()
                .enumerate()
                .position(|(index, event)| scope_opening_event(context, model, index, event));
            let tail = boundary.map(|index| {
                let native = context.data_mut(|data| {
                    data.get_temp_mut_or_default::<NativeNavigationInput>(native_navigation_input_id())
                        .tail(index, index)
                });
                (events.split_off(index), native)
            });
            context.input_mut(|input| input.events = events);
            tail
        } else {
            None
        };
    let mut scope_close = if scope_tail.is_none() {
        scope_keyboard(context, model, commands)
    } else {
        None
    };
    if !preview_render::retains_image(model) {
        preview_render::release_texture(context);
    }
    action_render::keyboard(context, model, commands);
    // Ctrl+, is what every desktop means by "open preferences". It is consumed
    // from the egui frame rather than translated out of the raw key event so
    // that the headless frame builder answers to the shortcut exactly as the
    // window does, and so the query field never also receives the comma.
    let open_settings = !egui_popup_open(context)
        && model.page.as_ref().is_none_or(|page| page.frame.web.is_none())
        && context.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::Comma));
    if open_settings && model.navigation.inline_arguments.is_none() {
        commands.push(UiCommand::OpenSettings);
    }
    // Page rasters and an engine frame belong only to the page that supplied
    // them. A closed page has no draw call in which the live-frame caches can
    // evict their old handles, so release both caches here.
    if model.page.is_none()
        && model.navigation.standard.as_ref().is_none_or(|s| {
            model.navigation.standard_refresh_pending
                || !matches!(
                    s.descriptor.view,
                    crikey_core::structured_view::StandardView::Grid(_)
                )
        })
    {
        release_page_textures(context);
        release_web_texture(context);
        clear_web_page_geometry(context);
    }
    egui::CentralPanel::default()
        .frame(
            Frame::default()
                .fill(canvas_fill(colors, transparent))
                // The window is undecorated, so this fill *is* the launcher's
                // silhouette: nothing else paints its edge, and the corners it
                // leaves unpainted are the corners the desktop shows through.
                // The surface is configured to carry alpha for exactly this
                // reason -- see `GraphicsState::initialize`.
                //
                // Zero when the user has turned the corners off, which squares
                // the silhouette rather than hiding a rounded one: there would
                // be nothing behind the corners to show.
                .rounding(Rounding::same(if model.rounded_corners {
                    colors.metrics.radius_window
                } else {
                    0.0
                }))
                .inner_margin(Margin::same(colors.metrics.panel_margin)),
        )
        .show(context, |ui| {
            draw_query(ui, model, commands, colors, scope_tail.is_some());
            if let Some((events, native)) = scope_tail.take() {
                ui.input_mut(|input| input.events = events);
                context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
                scope_close = scope_keyboard(context, model, commands);
            }
            if !model.settings_open
                && model.page.is_none()
                && (!model.navigation.scopes.is_empty() || model.navigation.selected_scope.is_some())
            {
                let selected = model.navigation.selected_scope.as_ref();
                let available = selected.and_then(|identity| {
                    model
                        .navigation
                        .scopes
                        .iter()
                        .find(|choice| &choice.identity == identity)
                });
                let unavailable = selected.is_some() && available.is_none();
                ui.horizontal(|ui| {
                    if unavailable {
                        ui.label("Unavailable scope");
                        if ui.button("All").clicked() {
                            commands.push(UiCommand::SetScope(None));
                        }
                    }
                    let label = if unavailable {
                        "Choose scope"
                    } else {
                        available.map_or("All", |choice| choice.label.as_str())
                    };
                    let id = ui.make_persistent_id(egui::Id::new("root-scope"));
                    ui.ctx().data_mut(|data| data.insert_temp(scope_picker_id(), id));
                    let cursor = ui.ctx().data(|data| data.get_temp::<usize>(scope_picker_id()));
                    if cursor.is_some() {
                        ui.memory_mut(|memory| {
                            memory.request_focus(id);
                            memory.open_popup(id.with("popup"));
                        });
                    }
                    let response = egui::ComboBox::from_id_salt("root-scope")
                        .selected_text(label)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(
                                    cursor.map_or(selected.is_none(), |index| index == 0),
                                    "All",
                                )
                                .clicked()
                            {
                                commands.push(UiCommand::SetScope(None));
                            }
                            for (index, choice) in model.navigation.scopes.iter().enumerate() {
                                if ui
                                    .selectable_label(
                                        cursor.map_or(selected == Some(&choice.identity), |cursor| {
                                            cursor == index + 1
                                        }),
                                        &choice.label,
                                    )
                                    .clicked()
                                {
                                    commands.push(UiCommand::SetScope(Some(choice.identity.clone())));
                                }
                            }
                        })
                        .response;
                    ui.ctx()
                        .data_mut(|data| data.insert_temp(scope_picker_id(), response.rect));
                    response
                        .on_hover_text("Alt+Down: choose scope; Up/Down: move; Enter: select; Esc: close");
                });
            }
            if !model.settings_open
                && model.page.is_none()
                && model.navigation.inline_arguments.is_some()
                && !model.navigation.standard_refresh_pending
            {
                egui::ScrollArea::vertical()
                    .id_salt("inline-input")
                    .max_height(colors.metrics.scaled(240.0))
                    .show(ui, |ui| {
                        if let Some(submission) = typed.editor.draw(
                            ui,
                            model.navigation.inline_arguments.as_ref(),
                            commands,
                            typed.admit_input,
                        ) {
                            typed.submissions.push(submission);
                        }
                    });
            } else {
                typed.editor.clear();
            }
            if !model.settings_open
                && (model.navigation.can_go_back || model.navigation.unavailable.is_some())
            {
                ui.horizontal(|ui| {
                    if model.navigation.can_go_back
                        && navigation_button(ui, model, "Back", crate::navigation::NavigationAction::Cancel)
                            .clicked()
                    {
                        commands.push(UiCommand::Back);
                    }
                    ui.label(model.navigation.title.as_ref());
                });
            }
            if let Some(reason) = model
                .navigation
                .unavailable
                .as_ref()
                .filter(|_| !model.settings_open)
            {
                ui.add(egui::Label::new(reason).truncate()).on_hover_text(reason);
            }
            for diagnostic in model.navigation.interface_diagnostics.iter().flatten() {
                let width = ui.available_width();
                bounded_text(
                    ui,
                    RichText::new(diagnostic.as_ref())
                        .text_style(TextStyle::Body)
                        .color(colors.warning),
                    width,
                    colors.metrics.control_height,
                    egui::Sense::hover(),
                )
                .on_hover_text(diagnostic.as_ref());
            }
            if !model.navigation.recall.is_empty() {
                ui.label("Submitted searches");
                egui::ScrollArea::vertical()
                    .max_height((ui.available_height() - colors.metrics.footer_height).max(0.0))
                    .show(ui, |ui| {
                        for (index, query) in model.navigation.recall.iter().enumerate() {
                            let response =
                                ui.selectable_label(index == model.navigation.recall_selected, query);
                            if response.clicked() {
                                commands.push(UiCommand::SetQuery(query.clone()));
                            }
                            if index == model.navigation.recall_selected {
                                response.scroll_to_me(None);
                            }
                        }
                    });
            } else if let Some(page) = &model.page {
                // A page takes the result area for the same reason the
                // settings surface does, and it is drawn in the same place:
                // below the query field, above the status line. The model
                // keeps the two mutually exclusive, so this is a branch rather
                // than a stack.
                ui.add_space(colors.metrics.space_3);
                draw_page(ui, page, commands, colors, native_web_input);
            } else if model.settings_open {
                // The settings surface takes the result area rather than
                // floating over it: the launcher is one column, and a list the
                // user cannot reach behind a panel is only noise.
                ui.add_space(colors.metrics.space_3);
                ui.scope(|ui| {
                    ui.set_max_height(
                        (ui.available_height() - colors.metrics.footer_height - colors.metrics.space_3)
                            .max(0.0),
                    );
                    draw_settings(ui, model, commands, colors);
                });
            } else if model.navigation.standard_route {
                standard_render::draw(ui, model, commands, colors);
            } else if shows_results(model)
                && !(model.navigation.can_go_back && model.navigation.unavailable.is_some())
            {
                // A launcher with nothing to list is the query field and
                // nothing else: no card, no list, and none of the spacing that
                // would hold room for one. The predicate is shared with
                // `desired_window_height` so the layout and the window it is
                // laid out in cannot disagree about whether there is a list --
                // when they did, a search that matched nothing put the footer
                // on the window's bottom edge.
                ui.add_space(colors.metrics.space_3);
                preview_render::draw_results_and_preview(ui, model, commands, colors);
                if model.action_panel.is_some() {
                    ui.add_space(colors.metrics.space_3);
                    draw_actions(ui, model, commands, colors);
                }
            }
            ui.add_space(colors.metrics.space_3);
            draw_status(ui, model, commands, colors);
        });
    if open_settings && model.navigation.inline_arguments.is_some() {
        commands.push(UiCommand::OpenSettings);
    }
    scope_close
}

fn draw_query(
    ui: &mut egui::Ui,
    model: &ViewModel,
    commands: &mut Vec<UiCommand>,
    colors: &theme::Palette,
    before_scope: bool,
) {
    // One filled pill, no border: the field is the only thing on the canvas
    // above the list, and at [`theme::TEXT_QUERY`] the text says "type here"
    // more plainly than an outline would. The fill is a whole surface tier
    // above the canvas so that the pill is still unmistakably a field.
    Frame::default()
        .fill(colors.surface)
        .rounding(Rounding::same(colors.metrics.radius_medium))
        .show(ui, |ui| {
            let query_id = query_edit_id();
            let collection = is_standard_collection(model);
            let query_interactive = (!model.navigation.standard_route || collection)
                && !model.settings_open
                && model.page.is_none()
                && model.action_panel.is_none()
                && model.navigation.inline_arguments.is_none()
                && !model.preview.focused
                && (before_scope || !scope_owns_keyboard(ui.ctx()))
                && (before_scope || !egui_popup_open(ui.ctx()))
                && !(model.navigation.can_go_back
                    && model.navigation.unavailable.is_some()
                    && model.navigation.standard.is_none());
            if collection
                && query_interactive
                && ui.input(|input| {
                    input.events.iter().any(|event| {
                        matches!(
                            event,
                            egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Ime(_)
                        )
                    })
                })
            {
                ui.memory_mut(|memory| memory.request_focus(query_id));
            }
            let mut query = model.query.clone();
            // The pill has no margin of its own: the editor's own padding is
            // the field's padding, which keeps [`theme::FIELD_HEIGHT`] the
            // height of what is actually drawn.
            let response = ui.add_sized(
                [ui.available_width(), colors.metrics.field_height],
                TextEdit::singleline(&mut query)
                    .id(query_edit_id())
                    .font(TextStyle::Heading)
                    .hint_text("Search apps, files, and actions")
                    .hint_text_font(TextStyle::Heading)
                    .desired_width(f32::INFINITY)
                    .margin(Margin::symmetric(colors.metrics.space_3, colors.metrics.space_1))
                    .frame(false)
                    .interactive(query_interactive)
                    .lock_focus(true),
            );

            // The query field takes the keyboard back on every frame, which is
            // right for a launcher whose only job is typing -- except while the
            // settings surface or a page is open, where it would tear focus out
            // of the editor or node the user is working in.
            //
            // A page needs the focus *surrendered* as well as not re-taken.
            // The field held the keyboard on the frame before the page opened,
            // and an editor that keeps it goes on swallowing every `Text`
            // event, so the user would type into a query they cannot see
            // instead of into the field the page is showing them.
            if !query_interactive {
                if response.has_focus() {
                    response.surrender_focus();
                }
            } else {
                response.request_focus();
            }
            if response.clicked() && collection {
                ui.data_mut(|data| data.insert_temp(query_id.with("collection-navigation"), false));
            }
            if response.changed() {
                flatten_line_breaks(&mut query);
                commands.push(UiCommand::SetQuery(query));
            }
            // Recall acceptance shares the ordered single-line editor boundary
            // with Actions: preceding edits are emitted first; text after
            // Return is not allowed to replace the accepted picker entry.
            if !model.settings_open
                && model.page.is_none()
                && model.action_panel.is_none()
                && model.navigation.inline_arguments.is_none()
                && ui.ctx().data(|data| {
                    data.get_temp::<bool>(egui::Id::new("crikey-navigation-activate"))
                        .unwrap_or(false)
                })
            {
                if let Some(command) =
                    navigation_command(crate::navigation::NavigationAction::Activate, model)
                {
                    commands.push(command);
                }
            }
        });
}

/// Collapses the line breaks a paste can smuggle into the query field.
///
/// A single-line `TextEdit` only stops the Enter key; a clipboard paste is
/// inserted verbatim, so pasting several lines leaves real line breaks in text
/// the rest of the launcher treats as one line and hands to plugins as a search
/// string. Each break becomes one space, which keeps every following character
/// at the position the text cursor already points at, and the string is only
/// rebuilt when there is something to replace.
fn flatten_line_breaks(text: &mut String) {
    if text.contains(['\n', '\r']) {
        *text = text.replace(['\n', '\r'], " ");
    }
}

/// Logical selection intent and layout last painted by this renderer.
///
/// A fresh allocation is not navigation: host recomposition may publish the
/// same choices while the user is reading farther down the list.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ScrollAnchor {
    generation: crikey_core::Generation,
    revision: u64,
    selected: usize,
    /// Unscrolled row top and height, rounded to physical pixels so wheel
    /// translation cannot masquerade as a layout change.
    row_geometry: egui::Vec2,
}

fn scroll_anchor_id() -> egui::Id {
    egui::Id::new("crikey-result-scroll-anchor")
}

fn draw_results(
    ui: &mut egui::Ui,
    model: &ViewModel,
    commands: &mut Vec<UiCommand>,
    colors: &theme::Palette,
    body_height: Option<f32>,
) {
    let restoration_id = egui::Id::new("crikey.logical-scroll-restoration");
    // Nothing below the field until there is something to put there. The card
    // that used to stand here said "Searching" or "No matches" inside a
    // full-width box, so the moment a key was pressed the launcher grew into a
    // large empty panel and stayed that way until results arrived. The status
    // line already carries both states -- a spinner while providers respond, a
    // result count once they have -- without taking the room.
    if model.rows.is_empty() {
        return;
    }

    let previous_restoration = ui.data(|data| data.get_temp::<u64>(restoration_id));
    let mut restoring = model.navigation.preserve_scroll
        && model.navigation.restoration != 0
        && previous_restoration != Some(model.navigation.restoration);

    // What the list may occupy is what is left after everything drawn under
    // it, measured rather than guessed. This used to subtract a flat
    // [`theme::SPACE_8`], which was short of the footer: a list long enough to
    // clamp the window to its expanded height pushed the "120 results" row
    // past the bottom edge, and the owner of a 1600x1000 screen saw only its
    // top few pixels.
    //
    // The central panel's bottom inner margin is already outside
    // `available_height`, so it must not be counted again here.
    //
    // The bounded sheet scrolls internally and reserves the same geometry even
    // when its target has disappeared and it displays an invalidation.
    let overlay = if model.action_panel.is_some() {
        (colors.metrics.item_spacing_y + colors.metrics.space_3)
            + colors.metrics.scaled(actions_overlay_height())
    } else {
        0.0
    };
    let reserved =
        overlay + (colors.metrics.item_spacing_y + colors.metrics.space_3) + colors.metrics.footer_height;
    let list_height = body_height.unwrap_or_else(|| (ui.available_height() - reserved).max(0.0));
    // ScrollArea's aligned target subtracts the parent UI's item spacing,
    // not the zero spacing we give its row contents. Compensate so a logical
    // row offset is restored exactly rather than acquiring that reveal margin.
    let restoration_spacing = ui.spacing().item_spacing.y;
    let mut requested_offset = None;
    let mut reachable = false;
    egui::ScrollArea::vertical()
        // Vertically the list is exactly as tall as its rows, up to the cap:
        // filling the cap regardless would put empty space between the last
        // result and the status line, which is what makes a three-result search
        // look like a mostly empty window.
        .auto_shrink([false, true])
        .max_height(list_height)
        .show_viewport(ui, |ui, viewport| {
            // egui expands the paint clip for strokes; logical anchors use the
            // actual viewport, or its extra margin changes the first row on restore.
            let scroll_viewport =
                egui::Rect::from_min_size(ui.max_rect().min + viewport.min.to_vec2(), viewport.size())
                    .intersect(ui.clip_rect());
            ui.set_min_width(ui.available_width());
            // The gap between rows is exactly ROW_GAP, which the window height
            // is computed from. egui's own item spacing would be added on top
            // of it and put the arithmetic out by a few pixels per row.
            ui.spacing_mut().item_spacing.y = 0.0;
            // A wheel gesture over this list supersedes an unfinished return,
            // even if the short publication cannot scroll yet.
            if ui.rect_contains_pointer(ui.clip_rect()) && ui.input(|input| input.raw_scroll_delta.y != 0.0) {
                restoring = false;
            }
            let content_top = ui.next_widget_position().y;
            let mut selected_row = None;
            let mut first_visible = None;
            let mut restoration_rect = None;
            for (index, row) in model.rows.iter().enumerate() {
                if let Some(header) = model
                    .navigation
                    .section_headers
                    .iter()
                    .find(|header| header.row == index)
                {
                    ui.add_sized([ui.available_width(), 24.0], egui::Label::new(&header.label));
                }
                let response = draw_result_row(ui, row, model, index == model.selected, commands, colors);
                let response = if model.navigation.standard.is_some() {
                    let response = response.interact(egui::Sense::click());
                    standard_render::pointer_click(ui, &response, model, row, commands);
                    response
                } else {
                    response
                };
                record_collection_focus(ui.ctx(), model, &response);
                if first_visible.is_none()
                    && response.rect.max.y > scroll_viewport.top()
                    && response.rect.min.y < scroll_viewport.bottom()
                {
                    first_visible = Some(crate::LogicalScroll {
                        row: index,
                        offset: (scroll_viewport.top() - response.rect.top()).max(0.0),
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
                    requested_offset =
                        Some(response.rect.top() - content_top + model.navigation.scroll.offset);
                    restoration_rect =
                        Some(response.rect.translate(vec2(0.0, model.navigation.scroll.offset)));
                }
                if index == model.selected {
                    selected_row = Some(response);
                }
                if index + 1 != model.rows.len() {
                    ui.add_space(colors.metrics.row_gap);
                }
            }
            if let Some(rect) = restoration_rect {
                reachable = model.navigation.scroll.row < model.rows.len()
                    && requested_offset.is_some_and(|offset| {
                        offset <= (ui.min_rect().height() - viewport.height()).max(0.0)
                    });
                // An unreachable partial anchor must not start an animation
                // that clamps to zero and requests another identical paint.
                if !model.pending_plugins || reachable {
                    ui.scroll_to_rect(rect.translate(vec2(0.0, restoration_spacing)), Some(Align::Min));
                }
            }
            if !restoring {
                if let Some(scroll) = first_visible {
                    if let Some(view) = model.view {
                        commands.push(UiCommand::SetLogicalScroll { view, scroll });
                    }
                }
            }

            let Some(response) = selected_row else {
                return;
            };
            let scale = ui.ctx().pixels_per_point();
            let row_geometry = egui::vec2(
                ((response.rect.top() - ui.min_rect().top()) * scale).round(),
                (response.rect.height() * scale).round(),
            );
            let anchor = ScrollAnchor {
                generation: model.generation,
                revision: model.root_selection_revision,
                selected: model.selected,
                row_geometry,
            };
            let previous = ui.data(|data| data.get_temp::<ScrollAnchor>(scroll_anchor_id()));
            ui.data_mut(|data| data.insert_temp(scroll_anchor_id(), anchor));
            // Follow explicit intent and real logical row layout changes,
            // never a wheel offset or allocation-only host republication.
            let follow = previous.is_none_or(|previous| {
                previous.generation != anchor.generation
                    || previous.revision != anchor.revision
                    || previous.selected != anchor.selected
                    || previous.row_geometry != anchor.row_geometry
            });
            if follow && !restoring && !model.navigation.preserve_scroll {
                response.scroll_to_me(None);
            }
        });
    // A partial list may clamp the requested viewport. Keep the original
    // model anchor, and retry on publication instead of reporting that clamp
    // back through SetLogicalScroll. Only a reachable or terminal restoration
    // consumes the token; no retained row snapshots or per-frame copies.
    if !restoring || !model.pending_plugins || reachable {
        ui.data_mut(|data| data.insert_temp(restoration_id, model.navigation.restoration));
    }
}

#[path = "preview_render.rs"]
mod preview_render;

#[path = "standard_render.rs"]
mod standard_render;

/// Draws one result row and hands back the response covering it, which is what
/// [`draw_results`] needs to decide whether the list should follow the
/// selection. The row itself never scrolls: only the list knows whether the
/// user has scrolled it since.
fn actionless_primary(row: &ResultRow, model: &ViewModel) -> bool {
    let crate::ActionTarget::Result { owner, item } = &row.target else {
        return false;
    };
    if let Some(surface) = &model.navigation.standard {
        return surface.descriptor.definitions.iter().any(|definition| {
            &definition.item.plugin_id == owner
                && &definition.item.stable_id == item
                && definition.item.actions.is_empty()
                && definition.actionless_policy.is_some()
        });
    }
    model
        .navigation
        .actionless_targets
        .iter()
        .any(|target| &target.owner == owner && &target.item == item)
}

fn root_primary_command(row: &ResultRow, model: &ViewModel) -> Option<UiCommand> {
    if model.navigation.standard.is_some() {
        return standard_render::primary_command(model);
    }
    row.primary_command(model.generation, &model.query).or_else(|| {
        actionless_primary(row, model).then(|| UiCommand::ActivateActionless {
            target: row.target.clone(),
        })
    })
}

fn draw_result_row(
    ui: &mut egui::Ui,
    row: &ResultRow,
    model: &ViewModel,
    selected: bool,
    commands: &mut Vec<UiCommand>,
    colors: &theme::Palette,
) -> egui::Response {
    // Only the selected row is a shape at all. A fill and a border on every
    // row is what made the list read as a stack of cards, and it left the
    // selection competing with a dozen other outlines instead of being the
    // only one on screen: the rest of the rows are text on the canvas, and
    // what separates them is their own leading.
    let (fill, stroke) = if selected {
        (colors.accent_soft, Stroke::new(1.0_f32, colors.accent))
    } else {
        (egui::Color32::TRANSPARENT, Stroke::NONE)
    };
    let frame = Frame::default()
        .fill(fill)
        .stroke(stroke)
        .rounding(Rounding::same(colors.metrics.radius_small))
        .inner_margin(Margin::symmetric(
            colors.metrics.row_pad_x,
            colors.metrics.row_pad_y,
        ))
        .show(ui, |ui| {
            // Every row is as wide as the list, not as wide as its own text.
            // An egui frame shrinks to its content, so without this the rows
            // end wherever their label happens to end and the list reads as a
            // ragged column of differently sized cards -- and the selected row,
            // which alone is stretched by the scroll area's minimum width,
            // looks like a different kind of thing from the rest.
            ui.set_min_width(ui.available_width());
            // And exactly as tall as every other row, description or not, so
            // the list is a regular column and the window can be sized from the
            // row count. The padding is outside this, hence the subtraction.
            ui.set_min_height(colors.metrics.row_height - 2.0 * colors.metrics.row_pad_y);
            // Horizontally the icon stands away from the text; vertically the
            // label and the line under it are one thing, so they are set
            // tighter than anything else in the window.
            ui.spacing_mut().item_spacing = vec2(colors.metrics.space_2, colors.metrics.row_line_gap);
            ui.horizontal(|ui| {
                draw_row_icon(ui, row, colors);
                ui.vertical(|ui| {
                    // Truncated rather than wrapped: a row that grew a second
                    // line for a long path would break the row arithmetic the
                    // window height is computed from.
                    ui.add(egui::Label::new(highlighted_label(row, colors)).truncate());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = colors.metrics.space_1;
                        if let Some(status) = &row.status {
                            // Failure feedback replaces metadata, rather than
                            // losing its entire width to a long description.
                            ui.add(
                                egui::Label::new(
                                    RichText::new(status)
                                        .size(colors.metrics.text_small)
                                        .color(colors.warning),
                                )
                                .truncate(),
                            )
                            .on_hover_text(status);
                        } else {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(row_metadata(row))
                                        .size(colors.metrics.text_small)
                                        .color(colors.text_muted),
                                )
                                .truncate(),
                            );
                            if let Some(hint) = &row.argument_hint {
                                ui.label(
                                    RichText::new(hint)
                                        .size(colors.metrics.text_small)
                                        .color(colors.accent),
                                );
                            }
                            if let Some(state) = &row.command_state {
                                for alias in &state.aliases {
                                    ui.label(RichText::new(alias).small().color(colors.accent));
                                }
                                if let Some(hotkey) = &state.hotkey {
                                    ui.label(RichText::new(hotkey).small().color(colors.text_muted));
                                }
                            }
                        }
                    });
                });
                if selected && ui.max_rect().width() > 520.0 && model.navigation.inline_arguments.is_none() {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Actions").clicked() {
                            commands.push(UiCommand::ShowActions);
                        }
                        if (row.has_primary_action() || actionless_primary(row, model))
                            && ui.button("Run").clicked()
                        {
                            if let Some(command) = root_primary_command(row, model) {
                                commands.push(command);
                            }
                        }
                    });
                }
            });
        });
    frame.response
}

/// The one muted line under a row's label: what the result is, and where it
/// came from.
///
/// One line and one galley rather than a stacked description, category and
/// plugin name. Three lines of text needed a row half again as tall as this
/// one, and rows tall enough to hold three lines are what made a five-result
/// search fill the screen.
fn row_metadata(row: &ResultRow) -> String {
    // Interpuncts, because the parts are peers: the description is the most
    // useful of them, so it leads.
    let mut line = String::with_capacity(row.description.len() + row.category.len() + row.plugin_name.len());
    for part in [
        row.description.as_str(),
        row.category.as_str(),
        row.plugin_name.as_str(),
    ] {
        if part.is_empty() {
            continue;
        }
        if !line.is_empty() {
            line.push_str("  ·  ");
        }
        line.push_str(part);
    }
    if let crate::ActionTarget::Command(reference) = &row.target {
        if !line.is_empty() {
            line.push_str("  ·  ");
        }
        line.push_str(&reference.provider_id.0);
        line.push_str(" / ");
        line.push_str(&reference.command_id);
    }
    line
}

/// How many icon textures one context retains before the cache is dropped
/// whole.
///
/// A launcher session can walk past thousands of distinct icons, and a texture
/// nothing draws is still GPU memory. Dropping the whole map rather than
/// evicting one entry keeps the policy to a single branch: the next frame
/// re-uploads only the icons it actually draws, which is at most a screenful,
/// and the decoded pixels are still in the row model, so nothing is re-decoded.
const MAX_ICON_TEXTURES: usize = 256;

/// Uploaded icon textures, keyed by the content identity of the pixels.
///
/// Keyed on content rather than on the icon reference because a reference is not
/// unique to one image: the theme behind a themed name can be replaced while the
/// launcher runs, and two references routinely resolve to the same file. Keying
/// on the reference would draw the stale texture in the first case and upload
/// the same pixels twice in the second.
#[derive(Default)]
struct IconTextures {
    by_content: HashMap<u64, TextureHandle>,
}

/// `egui::TextureHandle` is not `Debug`, and the workspace requires every type
/// to be: the count is what a diagnostic wants anyway, since the handles
/// themselves are opaque ids.
impl fmt::Debug for IconTextures {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IconTextures")
            .field("uploaded", &self.by_content.len())
            .finish()
    }
}

/// Draws `row`'s icon, or reserves exactly the space it would have taken.
///
/// The slot is allocated in both branches, and that is the point: a result list
/// whose rows shift sideways because one icon is missing, still loading or
/// undecodable is worse than one with no icons at all. "Absent", "not found" and
/// "failed to decode" all arrive here as `None` and are drawn identically.
fn draw_row_icon(ui: &mut egui::Ui, row: &ResultRow, colors: &theme::Palette) {
    let slot = vec2(colors.metrics.icon_size, colors.metrics.icon_size);
    match &row.icon {
        Some(icon) => {
            let texture = icon_texture(ui.ctx(), icon);
            ui.add(egui::Image::new(SizedTexture::new(texture.id(), slot)).fit_to_exact_size(slot));
        }
        None => {
            ui.allocate_space(slot);
        }
    }
}

/// The texture for one decoded icon, uploaded on first sight and reused after.
///
/// The cache lives in the context's own frame-persistent store rather than in
/// the renderer, because [`build_launcher_frame`] is a free function over a
/// context: a headless caller gets the same uploads, and therefore the same
/// frame, that the windowed renderer produces. The handle returned here is a
/// clone; the cache holds the one that keeps the texture alive.
fn icon_texture(context: &egui::Context, icon: &crikey_platform::IconImage) -> TextureHandle {
    let cache: Arc<Mutex<IconTextures>> = context.data_mut(|data| {
        Arc::clone(data.get_temp_mut_or_default::<Arc<Mutex<IconTextures>>>(egui::Id::NULL))
    });
    let mut cache = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let content = icon.content_id();
    if let Some(handle) = cache.by_content.get(&content) {
        return handle.clone();
    }
    // Keep the existing working set stable. If a result list is one icon over
    // capacity, evicting (or clearing) would make the next frame miss nearly
    // every texture; the overflow icon is cheap to upload again and does not
    // displace screenfuls of reusable handles.
    if cache.by_content.len() >= MAX_ICON_TEXTURES {
        let image =
            ColorImage::from_rgba_unmultiplied([icon.width() as usize, icon.height() as usize], icon.rgba());
        return context.load_texture(
            format!("crikey-icon-{content:016x}"),
            image,
            TextureOptions::LINEAR,
        );
    }
    let image =
        ColorImage::from_rgba_unmultiplied([icon.width() as usize, icon.height() as usize], icon.rgba());
    // Linear filtering because the slot is smaller than the icons are requested
    // at, so every icon is being minified rather than magnified.
    let handle = context.load_texture(
        format!("crikey-icon-{content:016x}"),
        image,
        TextureOptions::LINEAR,
    );
    cache.by_content.insert(content, handle.clone());
    handle
}

fn display_label(row: &ResultRow) -> &str {
    if row.label.is_empty() {
        "(unnamed result)"
    } else {
        &row.label
    }
}

fn highlighted_label(row: &ResultRow, colors: &theme::Palette) -> LayoutJob {
    let regular = TextFormat {
        font_id: FontId::new(colors.metrics.text_label, FontFamily::Proportional),
        color: colors.text,
        ..Default::default()
    };
    let highlighted = TextFormat {
        font_id: FontId::new(colors.metrics.text_label, FontFamily::Proportional),
        color: colors.accent,
        ..Default::default()
    };
    let mut job = LayoutJob::default();
    if row.label.is_empty() {
        job.append(display_label(row), 0.0, regular);
        return job;
    }

    let mut cursor = 0;
    for &(start, end) in &row.highlights {
        if start < cursor || start >= end {
            continue;
        }
        let Some(prefix) = row.label.get(cursor..start) else {
            continue;
        };
        let Some(matched) = row.label.get(start..end) else {
            continue;
        };
        job.append(prefix, 0.0, regular.clone());
        job.append(matched, 0.0, highlighted.clone());
        cursor = end;
    }
    if let Some(remainder) = row.label.get(cursor..) {
        job.append(remainder, 0.0, regular);
    }
    job
}

/// Fixed sheet budget, shared with its independently scrolling renderer.
fn actions_overlay_height() -> f32 {
    action_render::HEIGHT
}

#[path = "action_render.rs"]
mod action_render;

fn draw_actions(
    ui: &mut egui::Ui,
    model: &ViewModel,
    commands: &mut Vec<UiCommand>,
    colors: &theme::Palette,
) {
    action_render::draw(ui, model, commands, colors);
}

/// Draws the plugin-drawn page and turns this frame's input into page events
/// (spec 32).
///
/// The launcher draws the display list itself: what crosses the plugin
/// boundary is a vocabulary of shapes and the semantics attached to them,
/// never code, and pixels only as a bounded per-node raster. That is what
/// makes a page safe to show at all
/// -- a plugin can describe an ugly surface, but it cannot reach the GPU, the
/// window, or anything the launcher draws outside the rectangle below.
///
/// The rectangle is the whole point of the clip. Node coordinates are the
/// plugin's, so a negative `y` or a `height` larger than the surface is a
/// thing a plugin will do, by accident or otherwise, and without the clip it
/// would paint over the query field or the status line -- the one place the
/// user can read whose surface they are looking at.
/// The page area a window of this size will roughly offer, used only to open
/// a page before anything has been drawn.
///
/// An estimate, and honestly so: the exact area depends on a layout pass that
/// has not run yet. The renderer measures the real rectangle on the first
/// frame and reports it through [`UiCommand::ResizePage`], so this number is
/// what the plugin's very first display list is laid out against and nothing
/// more. Getting it close matters anyway - a first frame laid out for the
/// wrong width is a visible jump.
pub fn initial_page_viewport(
    window_width: u32,
    window_height: u32,
    appearance: &crate::appearance::ResolvedAppearance,
) -> (u32, u32) {
    let margins = (appearance.metrics().panel_margin * 2.0).round() as u32;
    let chrome = appearance.metrics().compact_window_height.ceil() as u32;
    (
        window_width.saturating_sub(margins).max(1),
        ((window_height as f32 * appearance.metrics().scale).ceil() as u32)
            .saturating_sub(chrome)
            .max(1),
    )
}

/// Tells the host how big the page area actually came out.
///
/// Display-list sizes are remembered per page. A web size is remembered for
/// the admitted engine identity as well: a replacement engine must receive the
/// measured viewport even when the page id and rectangle have not changed.
/// Identical repaints do not generate another resize.
fn report_page_size(ui: &egui::Ui, page: &PageSurface, rect: egui::Rect, commands: &mut Vec<UiCommand>) {
    let width = rect.width().max(0.0).round() as u32;
    let height = rect.height().max(0.0).round() as u32;
    if width == 0 || height == 0 {
        return;
    }
    let web = page.frame.web.is_some();
    let id = if web {
        egui::Id::new("crikey-web-page-size")
    } else {
        egui::Id::new(("crikey-page-size", page.page_id.as_str()))
    };
    let identity = if web { page.web_surface_id } else { None };
    let measured = (identity, width, height);
    let previous: Option<(Option<u64>, u32, u32)> = ui.data(|data| data.get_temp(id));
    if previous == Some(measured) {
        return;
    }
    ui.data_mut(|data| data.insert_temp(id, measured));
    commands.push(UiCommand::ResizePage { width, height });
}

fn draw_page(
    ui: &mut egui::Ui,
    page: &PageSurface,
    commands: &mut Vec<UiCommand>,
    colors: &theme::Palette,
    native_web_input: bool,
) {
    // What the page may occupy is what is left after the footer and the gap
    // above it, measured the way `draw_results` measures the list's room. The
    // central panel's bottom inner margin is already outside
    // `available_height` and must not be counted again. A surface that took
    // everything left would push the status line onto the window's bottom
    // edge, which is the same footer bug a matchless query used to cause from
    // the other direction.
    let room = (ui.available_height()
        - ((colors.metrics.item_spacing_y + colors.metrics.space_3) + colors.metrics.footer_height))
        .max(0.0);
    let (_, rect) = ui.allocate_space(vec2(ui.available_width(), room));

    // Intersected with the clip already in force rather than replacing it, so
    // a parent that has narrowed the clip -- a scroll area, the panel's own
    // margin -- still wins over the page.
    let mut page_ui = ui.new_child(UiBuilder::new().max_rect(rect));
    page_ui.set_clip_rect(rect.intersect(ui.clip_rect()));

    // The sheet the display list stands on, in the same surface tier as the
    // settings and action surfaces. Drawn by the host rather than left to the
    // plugin so that a page that draws nothing -- a first frame, a plugin that
    // has stopped answering -- is an empty panel instead of a hole in the
    // launcher.
    page_ui
        .painter()
        .rect_filled(rect, Rounding::same(colors.metrics.radius_medium), colors.surface);

    // A page that has never been answered is a bare sheet, and the only sign
    // that anything is happening sits in the footer -- which is not where the
    // user is looking after pressing Enter to open it. A plugin, or an engine,
    // that takes a few hundred milliseconds to produce its first frame reads
    // as a hang without this.
    //
    // Keyed on the page never having been answered, not on the display list
    // being empty: a plugin may publish an empty page deliberately -- a
    // cleared canvas, a submitted form -- and covering that with a spinner
    // would be wrong. Nor on `stale` alone, because a page that redraws on a
    // timer is stale between every frame, and blinking a spinner over the
    // picture it is already showing is the flicker the sheet exists to
    // prevent.
    //
    // A web surface is judged on whether it has ever accepted an engine
    // generation, because its plugin answers the instant it declares a URL
    // while the engine behind it takes hundreds of milliseconds to produce
    // anything. The generation floor survives texture eviction after a
    // `Gone`, so a surface that did paint does not regress to its first-frame
    // spinner.
    let loading = match &page.frame.web {
        Some(_) => page.web_generation == 0,
        None => page.stale && !page.answered,
    };
    if loading {
        let size = colors.metrics.icon_size;
        let centre = egui::Rect::from_center_size(rect.center(), vec2(size, size));
        page_ui.put(centre, egui::Spinner::new().size(size).color(colors.text_muted));
    }

    // Escape is the host's key. `web_command` already answers it on the native
    // window path and, by answering, keeps it out of egui entirely. Display
    // lists retain their existing shortcut route; web_frame_input handles
    // Escape in event order so earlier document input precedes the close and
    // later input cannot target a retired document.
    if page.frame.web.is_none()
        && page_ui.input_mut(|state| {
            let mut close = false;
            state.events.retain(|event| {
                if let egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed,
                    ..
                } = event
                {
                    close |= *pressed;
                    false
                } else {
                    true
                }
            });
            close
        })
    {
        commands.push(UiCommand::ClosePage);
    }

    // The host opened this page with a guess at its size; only the renderer
    // knows what the layout actually left it. Reporting the measurement is
    // what lets a plugin or engine lay out against the surface it really has,
    // and it is sent only when the number changes.
    report_page_size(&page_ui, page, rect, commands);

    if page.frame.web.is_some() {
        // A web surface is a single engine-painted raster. Its document owns
        // hit-testing and focus, so none of the display-list focus ring,
        // semantics, or node event code below may run.
        page_textures(page_ui.ctx(), &[]);
        remember_web_page_geometry(page_ui.ctx(), page, rect);
        if page.web_surface_id.is_some_and(|surface_id| surface_id != 0) {
            if let Some(geometry) = web_page_geometry(page_ui.ctx()) {
                let caret = geometry
                    .caret
                    .unwrap_or_else(|| egui::Rect::from_min_size(rect.min, egui::vec2(1.0, 1.0)));
                page_ui.ctx().output_mut(|output| {
                    // egui-winit 0.29 anchors the candidate window at `rect`.
                    // Publishing only a native cursor rectangle would leave
                    // IME disabled once the query field surrenders focus.
                    output.ime = Some(egui::output::IMEOutput {
                        rect: caret,
                        cursor_rect: caret,
                    });
                });
            }
        }
        let frame = page
            .web_frame
            .as_deref()
            .filter(|frame| Some(frame.surface_id) == page.web_surface_id);
        if let Some(texture) = web_texture(page_ui.ctx(), frame) {
            page_ui.painter().add(egui::epaint::RectShape {
                rect,
                rounding: Rounding::same(colors.metrics.radius_medium),
                fill: egui::Color32::WHITE,
                stroke: Stroke::NONE,
                blur_width: 0.0,
                fill_texture_id: texture,
                uv: RASTER_UV,
            });
        }
        // Native events already crossed the current surface's ownership
        // boundary. Their egui copies only update launcher chrome.
        web_frame_input(&page_ui, page, rect, commands, native_web_input);
        return;
    }

    release_web_texture(page_ui.ctx());
    clear_web_page_geometry(page_ui.ctx());

    let ring = page.frame.focus_ring();
    // The pointer is read before the focus is resolved, because a press on a
    // control is a focus move: resolving focus first and then handling the
    // press would spend a frame with the ring on the node the user just left.
    let pointer = page_pointer(&page_ui, page, rect);
    let focus = page_focus(&page_ui, page, &ring, pointer.as_ref(), commands);

    // Resolved for the whole display list before anything is painted, because
    // the cache's eviction policy is "the rasters this frame does not draw"
    // and that is a property of the list rather than of one node.
    let textures = page_textures(page_ui.ctx(), &page.frame.nodes);

    for (index, node) in page.frame.nodes.iter().enumerate() {
        let node_rect = node_rect(rect.min, node);
        paint_node(
            page_ui.painter(),
            node,
            node_rect,
            textures.get(&index).copied(),
            colors.metrics.text_body,
        );
        page_node_semantics(&page_ui, index, node, node_rect, focus, commands);
    }

    // Last, so nothing in the display list can paint over it. The ring is
    // host-drawn because the focus is host-owned: a plugin only learns of a
    // move through a `FocusChanged` event, which is one round trip later, so a
    // page drawing its own ring would always show it a frame behind the
    // keyboard.
    if let Some(node) = page.frame.node(focus) {
        let rect = node_rect(rect.min, node);
        page_ui.painter().rect_stroke(
            rect,
            Rounding::same(node_rounding(node, rect)),
            Stroke::new(1.0, colors.accent),
        );
    }

    if let Some(pointer) = pointer {
        pointer.report(commands);
    }
    page_keyboard(&page_ui, page, focus, commands);
}

/// Where a node lands on screen: the plugin's own coordinates, offset by the
/// page origin.
///
/// A negative or non-finite extent collapses to zero rather than producing an
/// inverted rectangle, which egui paints as nothing in some places and as a
/// shape mirrored about its own corner in others. `f32::NAN.max(0.0)` is zero,
/// so one clamp covers both.
fn node_rect(origin: egui::Pos2, node: &PageNode) -> egui::Rect {
    egui::Rect::from_min_size(
        origin + vec2(node.x, node.y),
        vec2(node.width.max(0.0), node.height.max(0.0)),
    )
}

/// The corner radius a node is actually drawn with.
///
/// Half the shorter side is the largest arc that still fits inside a
/// rectangle. egui takes a larger radius literally and tessellates the corners
/// past one another, so a wide flat button asking for a radius of 500 comes out
/// as a pinched hourglass rather than a pill. The plugin's number is therefore
/// clamped rather than trusted, and the same clamp is what the host's focus
/// ring uses so the outline follows the shape underneath it.
fn node_rounding(node: &PageNode, rect: egui::Rect) -> f32 {
    node.rounding.clamp(0.0, rect.size().min_elem() / 2.0)
}

/// A page colour as egui stores colour.
///
/// [`PageColor`] is straight RGBA, which is what a plugin can reason about;
/// egui stores premultiplied, so this is a conversion rather than a field copy.
/// Copying the channels across would darken every translucent fill a page
/// draws.
fn node_color(color: PageColor) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(color.r, color.g, color.b, color.a)
}

struct WebTexture {
    surface_id: u64,
    generation: u64,
    handle: TextureHandle,
}

impl fmt::Debug for WebTexture {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WebTexture")
            .field("surface_id", &self.surface_id)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

fn web_texture_id() -> egui::Id {
    egui::Id::new("crikey-web-texture")
}

/// Uploads at most one texture for the currently painted engine generation.
///
/// A repaint, pointer event, or size report that leaves the frame standing
/// reuses the handle. A new generation or surface replaces it atomically, so
/// the old handle drops as soon as no frame can sample it.
fn web_texture(context: &egui::Context, frame: Option<&WebSurfaceFrame>) -> Option<egui::TextureId> {
    let max_side = context.input(|input| input.max_texture_side);
    let Some(frame) = frame.filter(|frame| {
        frame.is_valid()
            && (frame.pixel_width as usize) <= max_side
            && (frame.pixel_height as usize) <= max_side
    }) else {
        release_web_texture(context);
        return None;
    };
    let retained: Arc<Mutex<Option<WebTexture>>> = context.data_mut(|data| {
        Arc::clone(data.get_temp_mut_or_default::<Arc<Mutex<Option<WebTexture>>>>(web_texture_id()))
    });
    let mut retained = retained.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(texture) = retained
        .as_ref()
        .filter(|texture| texture.surface_id == frame.surface_id && texture.generation == frame.generation)
    {
        return Some(texture.handle.id());
    }

    // WPE exports premultiplied pixels. Treating them as straight alpha would
    // multiply RGB a second time and visibly darken translucent content.
    let pixels = ColorImage::from_rgba_premultiplied(
        [frame.pixel_width as usize, frame.pixel_height as usize],
        &frame.rgba8,
    );
    let handle = context.load_texture(
        format!("crikey-web-surface-{}-{}", frame.surface_id, frame.generation),
        pixels,
        TextureOptions::LINEAR,
    );
    let id = handle.id();
    *retained = Some(WebTexture {
        surface_id: frame.surface_id,
        generation: frame.generation,
        handle,
    });
    Some(id)
}

fn release_web_texture(context: &egui::Context) {
    context.data_mut(|data| data.remove::<Arc<Mutex<Option<WebTexture>>>>(web_texture_id()));
}

#[derive(Debug, Clone, Copy)]
struct WebPageGeometry {
    surface_id: Option<u64>,
    rect: egui::Rect,
    caret: Option<egui::Rect>,
}

fn web_page_geometry_id() -> egui::Id {
    egui::Id::new("crikey-web-page-geometry")
}

fn remember_web_page_geometry(context: &egui::Context, page: &PageSurface, rect: egui::Rect) {
    let caret = page.web_caret_area.and_then(|(x, y, width, height)| {
        let caret = egui::Rect::from_min_size(rect.min + vec2(x, y), vec2(width.max(1.0), height.max(1.0)));
        (caret.is_finite() && width >= 0.0 && height >= 0.0).then_some(caret)
    });
    context.data_mut(|data| {
        data.insert_temp(
            web_page_geometry_id(),
            WebPageGeometry {
                surface_id: page.web_surface_id,
                rect,
                caret,
            },
        );
    });
}

fn web_page_geometry(context: &egui::Context) -> Option<WebPageGeometry> {
    context.data(|data| data.get_temp(web_page_geometry_id()))
}

fn clear_web_page_geometry(context: &egui::Context) {
    context.data_mut(|data| {
        data.remove::<WebPageGeometry>(web_page_geometry_id());
        data.remove::<Arc<Mutex<WebPointerState>>>(egui::Id::new("crikey-web-pointer"));
    });
}

fn web_modifiers(modifiers: egui::Modifiers) -> u32 {
    // Egui, like winit, has no active lock-state information.
    (u32::from(modifiers.shift) * WEB_MODIFIER_SHIFT)
        | (u32::from(modifiers.ctrl) * WEB_MODIFIER_CONTROL)
        | (u32::from(modifiers.alt) * WEB_MODIFIER_ALT)
        | (u32::from(modifiers.mac_cmd) * WEB_MODIFIER_META)
}

fn egui_web_button(button: egui::PointerButton) -> u32 {
    match button {
        egui::PointerButton::Primary => WEB_POINTER_BUTTON_LEFT,
        egui::PointerButton::Middle => WEB_POINTER_BUTTON_MIDDLE,
        egui::PointerButton::Secondary => WEB_POINTER_BUTTON_RIGHT,
        egui::PointerButton::Extra1 => 8,
        egui::PointerButton::Extra2 => 9,
    }
}

/// Pointer ownership is shared by the native and egui input routes. Tracking
/// only hover would lose a document's release when a drag crosses its edge.
#[derive(Debug, Default)]
struct WebPointerState {
    surface_id: Option<u64>,
    position: Option<egui::Pos2>,
    hovered: bool,
    /// Until a real motion re-enters, button/scroll events may carry stale
    /// inside coordinates. Captured endpoints must remain outside instead.
    departed: bool,
    pressed_buttons: Vec<u32>,
    scrolling: bool,
    touch_id: Option<(winit::event::DeviceId, u64)>,
}

impl WebPointerState {
    fn set_surface(&mut self, surface_id: Option<u64>) {
        if self.surface_id != surface_id {
            self.surface_id = surface_id;
            self.pressed_buttons.clear();
            self.hovered = false;
            self.scrolling = false;
            self.touch_id = None;
        }
    }

    fn captured(&self) -> bool {
        !self.pressed_buttons.is_empty()
    }

    fn local_position(&self, rect: egui::Rect) -> Option<(f32, f32)> {
        if self.departed {
            return self.captured().then_some((-1.0, -1.0));
        }
        let position = self.position.filter(|position| position.is_finite())?;
        (rect.contains(position) || self.captured())
            .then_some((position.x - rect.min.x, position.y - rect.min.y))
    }

    fn scroll_position(&mut self, rect: egui::Rect, phase: TouchPhase) -> Option<(f32, f32)> {
        if phase == TouchPhase::Started {
            self.scrolling = false;
        }
        let position = self.local_position(rect).or_else(|| {
            if self.departed {
                self.scrolling.then_some((-1.0, -1.0))
            } else {
                self.position
                    .filter(|position| self.scrolling && position.is_finite())
                    .map(|position| (position.x - rect.min.x, position.y - rect.min.y))
            }
        });
        self.scrolling = match phase {
            TouchPhase::Started => position.is_some(),
            TouchPhase::Ended | TouchPhase::Cancelled => false,
            TouchPhase::Moved => self.scrolling,
        };
        position
    }

    fn motion(&mut self, rect: egui::Rect) -> Option<(f32, f32)> {
        let position = self.position.filter(|position| position.is_finite())?;
        self.departed = false;
        let hovered = rect.contains(position);
        let deliver = hovered || self.hovered || self.captured();
        self.hovered = hovered;
        deliver.then_some((position.x - rect.min.x, position.y - rect.min.y))
    }

    fn departure(&mut self) -> Option<(f32, f32)> {
        // There is no leave variant in the engine protocol. Clear hover with
        // an outside endpoint while retaining button/scroll ownership. The
        // following release/scroll stop must use that endpoint too, not the
        // last inside position (which could falsely activate a control).
        let notify = !self.departed && (self.hovered || self.captured() || self.scrolling);
        self.departed = true;
        self.hovered = false;
        self.position = None;
        notify.then_some((-1.0, -1.0))
    }

    fn button(&mut self, rect: egui::Rect, button: u32, pressed: bool) -> Option<(f32, f32)> {
        if button == 0 {
            return None;
        }
        let position = self.local_position(rect)?;
        if pressed {
            if !self.pressed_buttons.contains(&button) {
                self.pressed_buttons.push(button);
            }
        } else {
            let index = self.pressed_buttons.iter().position(|held| *held == button)?;
            self.pressed_buttons.swap_remove(index);
        }
        Some(position)
    }

    fn native_touch_input(
        &mut self,
        rect: egui::Rect,
        touch: &Touch,
        pixels_per_point: f64,
        timestamp_ms: u64,
        modifiers: u32,
    ) -> [Option<WebSurfaceInput>; 2] {
        let mut inputs = [None, None];
        let Some(surface_id) = self.surface_id else {
            return inputs;
        };
        let identity = (touch.device_id, touch.id);
        if touch.phase != TouchPhase::Started && self.touch_id != Some(identity) {
            return inputs;
        }
        let position = web_logical_position(touch.location, pixels_per_point);
        if touch.phase == TouchPhase::Started {
            if self.touch_id.is_some()
                || self.captured()
                || self.scrolling
                || !position.is_finite()
                || !rect.contains(position)
            {
                // Chrome and invalid contacts own no document state. A later
                // move inside must not admit them or block another contact.
                return inputs;
            }
            self.touch_id = Some(identity);
        }
        self.position = Some(position);
        let motion = |(x, y)| WebSurfaceInput::PointerMove {
            surface_id,
            timestamp_ms,
            x,
            y,
            modifiers,
        };
        let button = |(x, y), pressed| WebSurfaceInput::PointerButton {
            surface_id,
            timestamp_ms,
            x,
            y,
            button: WEB_POINTER_BUTTON_LEFT,
            pressed,
            press_count: 1,
            modifiers,
        };
        match touch.phase {
            TouchPhase::Started => {
                inputs[0] = self.motion(rect).map(motion);
                inputs[1] = self
                    .button(rect, WEB_POINTER_BUTTON_LEFT, true)
                    .map(|position| button(position, true));
            }
            TouchPhase::Moved => inputs[0] = self.motion(rect).map(motion),
            TouchPhase::Ended => {
                inputs[0] = self
                    .button(rect, WEB_POINTER_BUTTON_LEFT, false)
                    .map(|position| button(position, false));
                inputs[1] = self.departure().map(motion);
                self.touch_id = None;
            }
            TouchPhase::Cancelled => {
                // Cancellation cannot activate the control under the last
                // contact position, but must release its captured button.
                inputs[0] = self.departure().map(motion);
                inputs[1] = self
                    .button(rect, WEB_POINTER_BUTTON_LEFT, false)
                    .map(|position| button(position, false));
                self.touch_id = None;
            }
        }
        inputs
    }
}

fn web_frame_pointer(context: &egui::Context) -> Arc<Mutex<WebPointerState>> {
    context.data_mut(|data| {
        Arc::clone(
            data.get_temp_mut_or_default::<Arc<Mutex<WebPointerState>>>(egui::Id::new("crikey-web-pointer")),
        )
    })
}

/// Headless-frame input route for web pages.
///
/// The native window path translates richer winit events before constructing
/// a frame, preserving hardware keycodes, repeat, wheel phase and IME ranges.
/// Its event copies inform chrome without fallback replay, including touch:
/// deferred contacts must never be delivered to a later surface identity.
/// Standalone frames preserve pointer/scroll/IME, named navigation keys and
/// modified printable shortcuts; missing hardware metadata remains zero.
/// Unmodified printable input remains text-only to avoid duplicate insertion.
fn web_frame_input(
    ui: &egui::Ui,
    page: &PageSurface,
    rect: egui::Rect,
    commands: &mut Vec<UiCommand>,
    native_web_input: bool,
) {
    if native_web_input {
        return;
    }
    let Some(surface_id) = page.web_surface_id.filter(|surface_id| *surface_id != 0) else {
        // Pending declarations own no document pointer state. In particular,
        // motion during admission must not leave a predecessor's coordinates
        // or touch capture frozen until the new surface becomes live.
        ui.ctx().data_mut(|data| {
            data.remove::<Arc<Mutex<WebPointerState>>>(egui::Id::new("crikey-web-pointer"));
        });
        // Escape remains host-owned while admission/startup is pending too.
        if ui.input(|state| {
            state.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::Escape,
                        pressed: true,
                        ..
                    }
                )
            })
        }) {
            commands.push(UiCommand::ClosePage);
        }
        return;
    };
    let retained = web_frame_pointer(ui.ctx());
    let mut pointer = lock_recover(&retained);
    pointer.set_surface(Some(surface_id));
    ui.input(|state| {
        let timestamp_ms = (state.time.max(0.0) * 1000.0) as u64;
        for event in &state.events {
            match event {
                egui::Event::PointerMoved(position) => {
                    pointer.position = Some(*position);
                    if let Some((x, y)) = pointer.motion(rect) {
                        commands.push(UiCommand::WebInput(WebSurfaceInput::PointerMove {
                            surface_id,
                            timestamp_ms,
                            x,
                            y,
                            modifiers: web_modifiers(state.modifiers),
                        }));
                    }
                }
                egui::Event::PointerGone => {
                    if let Some((x, y)) = pointer.departure() {
                        commands.push(UiCommand::WebInput(WebSurfaceInput::PointerMove {
                            surface_id,
                            timestamp_ms,
                            x,
                            y,
                            modifiers: web_modifiers(state.modifiers),
                        }));
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => {
                    pointer.position = Some(*pos);
                    let button = egui_web_button(*button);
                    if let Some((x, y)) = pointer.button(rect, button, *pressed) {
                        commands.push(UiCommand::WebInput(WebSurfaceInput::PointerButton {
                            surface_id,
                            timestamp_ms,
                            x,
                            y,
                            button,
                            pressed: *pressed,
                            press_count: 1,
                            modifiers: web_modifiers(*modifiers),
                        }));
                    }
                }
                egui::Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                } => {
                    let Some((x, y)) = pointer.local_position(rect) else {
                        continue;
                    };
                    let (delta, precise) = match unit {
                        egui::MouseWheelUnit::Point => (*delta, true),
                        egui::MouseWheelUnit::Line => (*delta, false),
                        egui::MouseWheelUnit::Page => (*delta * rect.size(), true),
                    };
                    commands.push(UiCommand::WebInput(WebSurfaceInput::Scroll {
                        surface_id,
                        timestamp_ms,
                        x,
                        y,
                        delta_x: delta.x,
                        delta_y: delta.y,
                        precise,
                        modifiers: web_modifiers(*modifiers),
                        stop: false,
                    }));
                }
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed,
                    ..
                } => {
                    if *pressed {
                        // Preserve earlier input, then stop at the session
                        // boundary. Later events cannot target this document.
                        commands.push(UiCommand::ClosePage);
                        break;
                    }
                }
                egui::Event::Key {
                    key,
                    pressed,
                    repeat,
                    modifiers,
                    ..
                } => {
                    if let Some(keysym) = egui_web_keysym(*key, *modifiers) {
                        commands.push(UiCommand::WebInput(WebSurfaceInput::Key {
                            surface_id,
                            timestamp_ms,
                            pressed: *pressed,
                            keysym,
                            hardware_keycode: 0,
                            repeat: *repeat,
                            modifiers: web_modifiers(*modifiers),
                        }));
                    }
                }
                egui::Event::Text(text) | egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                    commands.push(UiCommand::WebIme(WebImeEvent::Commit {
                        surface_id,
                        text: text.clone(),
                    }));
                }
                egui::Event::Ime(egui::ImeEvent::Preedit(text)) => {
                    commands.push(UiCommand::WebIme(WebImeEvent::Preedit {
                        surface_id,
                        text: text.clone(),
                        cursor: None,
                    }));
                }
                egui::Event::Ime(egui::ImeEvent::Disabled) => {
                    commands.push(UiCommand::WebIme(WebImeEvent::Preedit {
                        surface_id,
                        text: String::new(),
                        cursor: None,
                    }));
                }
                _ => {}
            }
        }
    });
}

fn egui_web_keysym(key: egui::Key, modifiers: egui::Modifiers) -> Option<u32> {
    let named = match key {
        egui::Key::ArrowDown => NamedKey::ArrowDown,
        egui::Key::ArrowLeft => NamedKey::ArrowLeft,
        egui::Key::ArrowRight => NamedKey::ArrowRight,
        egui::Key::ArrowUp => NamedKey::ArrowUp,
        egui::Key::Tab => NamedKey::Tab,
        egui::Key::Backspace => NamedKey::Backspace,
        egui::Key::Enter => NamedKey::Enter,
        egui::Key::Insert => NamedKey::Insert,
        egui::Key::Delete => NamedKey::Delete,
        egui::Key::Home => NamedKey::Home,
        egui::Key::End => NamedKey::End,
        egui::Key::PageUp => NamedKey::PageUp,
        egui::Key::PageDown => NamedKey::PageDown,
        _ => {
            if modifiers.ctrl || modifiers.alt || modifiers.command || modifiers.mac_cmd {
                let symbol = match key {
                    egui::Key::Space => " ",
                    egui::Key::Minus => "-",
                    egui::Key::Quote => "'",
                    _ => key.symbol_or_name(),
                };
                if let [byte] = symbol.as_bytes() {
                    if byte.is_ascii() {
                        return Some(u32::from(if modifiers.shift {
                            *byte
                        } else {
                            byte.to_ascii_lowercase()
                        }));
                    }
                }
            }
            let function = key.name().strip_prefix('F')?.parse::<u32>().ok()?;
            return (1..=35).contains(&function).then_some(0xffbd + function);
        }
    };
    Some(x_keysym(Key::Named(named), KeyLocation::Standard))
}

/// The font size a node's text is drawn at.
///
/// A `text_size` of zero is the plugin declining to choose, which the protocol
/// spells as the host's body size: a page that wants to look like the launcher
/// must not have to know the launcher's type scale, and one that hard coded
/// this number would stop matching the moment the scale moved.
fn node_text_size(node: &PageNode, default_size: f32) -> f32 {
    if node.text_size > 0.0 {
        node.text_size
    } else {
        default_size
    }
}

/// The whole of a raster, which is the only part of one a node ever draws: the
/// plugin decides what its picture contains, so the host has no business
/// showing a window onto it.
const RASTER_UV: egui::Rect = egui::Rect {
    min: egui::Pos2::ZERO,
    max: egui::pos2(1.0, 1.0),
};

/// Uploaded page rasters, keyed by the content identity of their pixels.
///
/// Separate from [`IconTextures`] because the lifetime is different, not
/// because the mechanism is: an icon belongs to the session and is worth
/// keeping past the row that showed it, while a raster belongs to the page
/// that supplied it and is worthless the moment that page stops drawing it.
#[derive(Default)]
struct PageTextures {
    by_content: HashMap<u64, TextureHandle>,
}

/// `egui::TextureHandle` is not `Debug` and the workspace requires every type
/// to be; the retained count is what a diagnostic wants anyway.
impl fmt::Debug for PageTextures {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PageTextures")
            .field("retained", &self.by_content.len())
            .finish()
    }
}

fn page_textures_id() -> egui::Id {
    egui::Id::new("crikey-page-textures")
}

/// Uploads the rasters this frame's display list draws, and says which texture
/// each image node samples.
///
/// Memoisation is the whole point. A page rebuilds its entire display list
/// every frame and is redrawn on every input event, so uploading here without
/// a cache would push up to `MAX_PAGE_IMAGE_TOTAL_BYTES` across the bus per
/// keystroke. Keyed on the pixels rather than on the node's position in the
/// list, because a plugin reorders and rebuilds nodes freely while the picture
/// inside them stays the same.
///
/// The map is rebuilt from the previous frame's rather than added to, and that
/// single move is also the eviction policy: what this frame does not draw is a
/// texture nothing will draw again, so it is dropped as `previous` goes out of
/// scope. A page that swaps its preview on every keystroke therefore holds one
/// texture rather than one per keystroke, and a page replaced by another page
/// keeps only what the new one happens to share. The one case with no draw
/// call to sweep it is a page that has closed, which [`draw_launcher`] handles
/// with [`release_page_textures`].
fn page_textures(context: &egui::Context, nodes: &[PageNode]) -> HashMap<usize, egui::TextureId> {
    let cache: Arc<Mutex<PageTextures>> = context.data_mut(|data| {
        Arc::clone(data.get_temp_mut_or_default::<Arc<Mutex<PageTextures>>>(page_textures_id()))
    });
    let mut cache = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = std::mem::take(&mut cache.by_content);

    let mut drawn = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        let Some(image) = node_raster(node) else {
            continue;
        };
        let key = raster_key(image);
        let handle = match previous.get(&key) {
            Some(handle) => handle.clone(),
            None => {
                let pixels = ColorImage::from_rgba_unmultiplied(
                    [image.pixel_width as usize, image.pixel_height as usize],
                    &image.rgba,
                );
                // Linear because a raster is as likely magnified as minified:
                // the node's rect is the plugin's choice and has no fixed
                // relationship to the raster's pixel extent.
                context.load_texture(
                    format!("crikey-page-raster-{key:016x}"),
                    pixels,
                    TextureOptions::LINEAR,
                )
            }
        };
        drawn.insert(index, handle.id());
        cache.by_content.insert(key, handle);
    }
    drawn
}

/// Drops every raster a page uploaded.
fn release_page_textures(context: &egui::Context) {
    context.data_mut(|data| data.remove::<Arc<Mutex<PageTextures>>>(page_textures_id()));
}

/// The raster a node draws, or `None` when it has none the host can draw.
///
/// `PageFrame::validate` already refuses a raster whose byte count disagrees
/// with its dimensions, and refuses an image on a non-image node. It is
/// checked again here because `ColorImage::from_rgba_unmultiplied` *panics* on
/// the mismatch: this path draws whatever the view model holds and re-derives
/// nothing, so a number that got past validation must cost the picture rather
/// than the window.
fn node_raster(node: &PageNode) -> Option<&PageImage> {
    let image = node.image.as_ref()?;
    let sized = !image.rgba.is_empty() && image.expected_bytes() == Some(image.rgba.len());
    (node.shape == NodeShape::Image && sized).then_some(image)
}

/// The identity of one raster inside this process's texture cache.
///
/// Hashed on every frame that draws it, unlike [`crikey_platform::IconImage`],
/// which carries an identity computed once when it was decoded: a `PageImage`
/// arrives from a plugin as bytes and there is nowhere on this side of the
/// boundary to memoise one. The dimensions are hashed with the pixels so that
/// two rasters differing only in shape -- a 1x2 and a 2x1 over the same four
/// pixels -- cannot share a texture.
fn raster_key(image: &PageImage) -> u64 {
    let mut hasher = DefaultHasher::new();
    image.pixel_width.hash(&mut hasher);
    image.pixel_height.hash(&mut hasher);
    image.rgba.hash(&mut hasher);
    hasher.finish()
}

/// Draws one display-list node (spec 32.4).
///
/// `texture` is the raster an [`NodeShape::Image`] node draws, already
/// uploaded by [`page_textures`]; every other shape ignores it.
fn paint_node(
    painter: &egui::Painter,
    node: &PageNode,
    rect: egui::Rect,
    texture: Option<egui::TextureId>,
    default_text_size: f32,
) {
    match node.shape {
        // A node that paints nothing is still a node: it carries a rect, a
        // role and a name, which is how an invisible hit target or a region
        // that exists only to be announced is spelled.
        NodeShape::None => {}
        NodeShape::Rect => {
            let rounding = Rounding::same(node_rounding(node, rect));
            // An invisible fill is not an error: alpha zero is how the
            // vocabulary spells a hit target with no appearance of its own, so
            // the fill is skipped rather than the node refused.
            if node.fill.is_visible() {
                painter.rect_filled(rect, rounding, node_color(node.fill));
            }
            if let Some(stroke) = node_stroke(node) {
                painter.rect_stroke(rect, rounding, stroke);
            }
        }
        NodeShape::Text => {
            if node.fill.is_visible() && !node.text.is_empty() {
                // Anchored at the node's top-left and never laid out inside
                // its width and height: the plugin owns the layout, so a host
                // that centred or wrapped the run would be second-guessing
                // coordinates the plugin has already computed everything else
                // against. The extent still matters -- it is the rect that
                // hit-tests and carries the node's semantics.
                painter.text(
                    rect.min,
                    Align2::LEFT_TOP,
                    &node.text,
                    FontId::proportional(node_text_size(node, default_text_size)),
                    node_color(node.fill),
                );
            }
        }
        NodeShape::Line => {
            if let Some(stroke) = node_stroke(node) {
                painter.line_segment([rect.min, rect.max], stroke);
            }
        }
        NodeShape::Circle => {
            // Inscribed rather than circumscribed: the node's rect is the room
            // the plugin reserved, and a circle drawn to the longer side would
            // leave it.
            painter.circle(
                rect.center(),
                rect.size().min_elem() / 2.0,
                node_color(node.fill),
                node_stroke(node).unwrap_or(Stroke::NONE),
            );
        }
        NodeShape::Image => {
            // Stretched into the node's rect: the raster's pixel extent and
            // the node's logical one are independent numbers, and the node is
            // the room the plugin reserved for the picture.
            //
            // Untinted, unlike every arm above. The plugin composed these
            // pixels itself, so `fill` -- which is the colour of the shapes
            // the *host* composes -- has nothing to say about them, and
            // multiplying it in would recolour a finished image.
            if let Some(texture) = texture {
                // A textured rectangle rather than a mesh, which is the same
                // shape the launcher's own icons come out as: `Painter::image`
                // would emit a mesh, and a mesh carries no rounding.
                painter.add(egui::epaint::RectShape {
                    rect,
                    // The node's own radius, clamped exactly as `Rect` and the
                    // host's focus ring clamp it, so a rounded thumbnail and
                    // the ring drawn around it agree on the corner.
                    rounding: Rounding::same(node_rounding(node, rect)),
                    fill: egui::Color32::WHITE,
                    stroke: Stroke::NONE,
                    blur_width: 0.0,
                    fill_texture_id: texture,
                    uv: RASTER_UV,
                });
            }
        }
    }
}

/// The outline a node is drawn with, or `None` when it has none.
///
/// Both halves have to say yes. A stroke colour with no width and a width with
/// no colour are each the plugin asking for nothing, and egui would tessellate
/// a degenerate shape for either.
fn node_stroke(node: &PageNode) -> Option<Stroke> {
    (node.stroke.is_visible() && node.stroke_width > 0.0)
        .then(|| Stroke::new(node.stroke_width, node_color(node.stroke)))
}

/// Gives one node the interaction and the widget semantics its role claims
/// (spec 32.5).
///
/// This is the whole reason the display-list vocabulary carries roles at all.
/// A plugin cannot reach into the launcher's widget tree, so the only way a
/// button it drew is *a button* to anything other than the eye is for the host
/// to allocate a real response over it and describe what it is.
///
/// Two tiers, because the roles are two kinds of thing. An interactive role
/// with a node id is a control: it takes a click sense, it can hold the
/// keyboard, and egui already reads Enter or Space on a focused clickable
/// widget as a primary click, so a keyboard press and a mouse press arrive by
/// the same route. An announced role -- Label, Heading -- is not operable and
/// must not become clickable, because a heading that answered the mouse would
/// be a control the plugin never asked for; it is registered with a hover
/// sense so that it still describes the region it covers.
///
/// What that delivers is bounded by how this workspace builds egui. AccessKit
/// is not enabled, so the information below reaches `PlatformOutput::events`
/// and stops there: no screen reader sees it. Carrying it correctly anyway is
/// what makes enabling AccessKit a build-configuration change rather than a
/// redesign of the vocabulary.
fn page_node_semantics(
    ui: &egui::Ui,
    index: usize,
    node: &PageNode,
    rect: egui::Rect,
    focus: u32,
    commands: &mut Vec<UiCommand>,
) {
    // Keyed by position in the display list rather than by node id: an
    // announced label is allowed to be anonymous, and two anonymous nodes must
    // not share one widget id. Node ids are unique within a validated frame,
    // but zero is not a node id at all.
    let id = ui.id().with(("crikey-page-node", index));
    if node.is_focusable() {
        let response = ui.interact(rect, id, egui::Sense::click());
        // The host owns the ring, so the keyboard is put where the ring says
        // rather than where egui's own Tab order would have left it.
        if focus == node.node_id && !response.has_focus() {
            response.request_focus();
        }
        if response.clicked() {
            commands.push(UiCommand::PageInput(page_event(
                PageInputKind::Activated,
                node.node_id,
            )));
        }
        response.widget_info(|| node_widget_info(node));
    } else if node.role.is_announced() {
        ui.interact(rect, id, egui::Sense::hover())
            .widget_info(|| node_widget_info(node));
    }
}

/// How a node describes itself to anything that asks what is under the pixels.
///
/// The name is [`crikey_core::PageNode::accessible_name`], which prefers the
/// node's explicit label over the text it happens to be drawing: a button
/// reading "OK" beside a label saying what it will do is named by the label,
/// and a node with neither has nothing worth announcing.
fn node_widget_info(node: &PageNode) -> egui::WidgetInfo {
    let name = node.accessible_name().unwrap_or_default();
    match node.role {
        // A checkbox carries its state as well as its name: "checked" is the
        // whole of what a checkbox says, and a role that dropped it would
        // describe two opposite controls identically.
        NodeRole::Checkbox => {
            egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, node.checked, name)
        }
        NodeRole::Button => egui::WidgetInfo::labeled(egui::WidgetType::Button, true, name),
        // The text a field is showing is its value, not its name, and the page
        // draws that text itself as an ordinary node; what the field
        // contributes here is that it *is* an editor, which is what decides
        // whether typing reaches the plugin at all.
        NodeRole::TextField => egui::WidgetInfo::text_edit(true, node.text.as_str(), node.text.as_str()),
        // Headings are labels to egui, which has no heading type. The label is
        // still carried, so the region is named even where its rank is not.
        NodeRole::Label | NodeRole::Heading => egui::WidgetInfo::labeled(egui::WidgetType::Label, true, name),
        // Reached only through the interactive tier above, and only if a role
        // is ever added to the vocabulary without being described here.
        NodeRole::None => egui::WidgetInfo::labeled(egui::WidgetType::Other, true, name),
    }
}

/// A page event carrying nothing but its kind and the node it is about.
fn page_event(kind: PageInputKind, node_id: u32) -> PageInput {
    PageInput {
        node_id,
        ..PageInput::new(kind)
    }
}

/// What one frame's pointer state means to the page.
///
/// Built before the focus is resolved and reported after the display list is
/// drawn, because those are two different questions about the same gesture: a
/// press moves the host's focus ring, and it is also an event the plugin has to
/// be told about.
struct PagePointer {
    /// Where the pointer is, in the page's own coordinates rather than the
    /// window's. The plugin issued the node coordinates and has no idea where
    /// the launcher put its surface, so a window-relative position would be
    /// meaningless to it.
    at: egui::Vec2,
    /// The topmost focusable node under the pointer, or zero for none.
    node: u32,
    moved: bool,
    pressed: bool,
    released: bool,
}

impl PagePointer {
    fn report(&self, commands: &mut Vec<UiCommand>) {
        for (report, kind) in [
            (self.moved, PageInputKind::PointerMoved),
            (self.pressed, PageInputKind::PointerPressed),
            (self.released, PageInputKind::PointerReleased),
        ] {
            if !report {
                continue;
            }
            let mut event = page_event(kind, self.node);
            event.x = self.at.x;
            event.y = self.at.y;
            commands.push(UiCommand::PageInput(event));
        }
    }
}

/// Reads this frame's pointer, hit-tested against the display list.
///
/// `None` when the pointer is outside the page, which covers a pointer that is
/// over the query field, over the footer, or off the window entirely: a plugin
/// must not be told about gestures aimed at the launcher's own chrome.
///
/// Motion is reported only when the position actually changed. The pointer
/// sitting still over a page that repaints on a timer is not a gesture, and
/// reporting it every frame would put one round trip per repaint on a plugin
/// that has nothing to answer.
fn page_pointer(ui: &egui::Ui, page: &PageSurface, rect: egui::Rect) -> Option<PagePointer> {
    let (at, pressed, released) = ui.input(|state| {
        (
            state.pointer.interact_pos(),
            state.pointer.button_pressed(egui::PointerButton::Primary),
            state.pointer.button_released(egui::PointerButton::Primary),
        )
    });
    let at = at?;
    if !rect.contains(at) {
        return None;
    }

    let id = egui::Id::new(("crikey-page-pointer", page.page_id.as_str()));
    let previous = ui.data(|data| data.get_temp::<egui::Pos2>(id));
    ui.data_mut(|data| data.insert_temp(id, at));
    Some(PagePointer {
        at: at - rect.min,
        node: page_hit_test(rect.min, &page.frame, at),
        moved: previous != Some(at),
        pressed,
        released,
    })
}

/// The node a pointer at `at` is on, or zero when it is on none.
///
/// Searched from the end of the display list, because the list is painted in
/// order and the node drawn last is the one the user can see. Focusable nodes
/// only: a node id is what the plugin is told, and an anonymous node has none
/// to tell it.
fn page_hit_test(origin: egui::Pos2, frame: &PageFrame, at: egui::Pos2) -> u32 {
    frame
        .nodes
        .iter()
        .rev()
        .find(|node| node.is_focusable() && node_rect(origin, node).contains(at))
        .map_or(0, |node| node.node_id)
}

/// Which node holds the page's keyboard, after this frame's press and Tab
/// (spec 32.5).
///
/// The ring is the host's. Tab and Shift+Tab walk
/// [`crikey_core::PageFrame::focus_ring`] -- the plugin's `focus_order`, then
/// document order -- and are consumed here rather than forwarded: a plugin that
/// saw them could not move the host's focus anyway, and one that swallowed
/// them would trap the keyboard inside its own surface. Where the ring has
/// moved *to* is reported, because a plugin that could not tell which control
/// the user is on could not draw anything that depends on it.
///
/// The plugin still gets to ask, through `PageFrame::focus_node`, and the
/// request wins on the frame it changes and not afterwards -- the same
/// once-only honouring [`focus_once`] gives the settings surface, and for the
/// same reason: a request re-applied every frame would pin the keyboard where
/// the plugin put it and leave Tab unable to move it at all.
fn page_focus(
    ui: &egui::Ui,
    page: &PageSurface,
    ring: &[u32],
    pointer: Option<&PagePointer>,
    commands: &mut Vec<UiCommand>,
) -> u32 {
    let id = egui::Id::new(("crikey-page-focus", page.page_id.as_str()));
    let stored = ui.data(|data| data.get_temp::<PageFocus>(id));
    let requested = page.frame.focus_node;
    let mut focus = match stored {
        // The stored focus stands while the plugin is asking for what it asked
        // for last time and the node it names is still in the ring: a frame
        // that dropped the focused node has to hand the keyboard somewhere.
        Some(state) if state.requested == requested && ring.contains(&state.node) => state.node,
        _ if ring.contains(&requested) => requested,
        _ => ring.first().copied().unwrap_or(0),
    };

    // A press on a control focuses it, which is why the pointer is read before
    // this runs. Tab is consumed either way, so a frame carrying both a press
    // and a Tab still spends the Tab rather than leaving it for the next frame
    // to replay.
    let step = ui.input_mut(|state| {
        if state.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab) {
            Some(false)
        } else if state.consume_key(egui::Modifiers::NONE, egui::Key::Tab) {
            Some(true)
        } else {
            None
        }
    });
    let pressed = pointer
        .filter(|pointer| pointer.pressed)
        .map(|pointer| pointer.node)
        .filter(|node| ring.contains(node));
    if let Some(node) = pressed {
        focus = node;
    } else if let Some(forward) = step {
        focus = page_focus_step(ring, focus, forward);
    }

    if stored.map(|state| state.node) != Some(focus) && focus != 0 {
        commands.push(UiCommand::PageInput(page_event(
            PageInputKind::FocusChanged,
            focus,
        )));
    }
    ui.data_mut(|data| {
        data.insert_temp(
            id,
            PageFocus {
                node: focus,
                requested,
            },
        )
    });
    focus
}

/// Where the keyboard is on the open page, and what the plugin was asking for
/// when it was put there.
///
/// Renderer state rather than view-model state, like [`ScrollAnchor`]: it
/// describes where this context left the keyboard, which no host and no other
/// renderer can answer. `requested` is carried so that a *change* in the
/// plugin's `focus_node` can be told apart from the same request arriving
/// again on every frame of a page that redraws on a timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PageFocus {
    node: u32,
    requested: u32,
}

/// The ring entry one step from `from`, wrapping.
///
/// Wrapping, unlike result navigation: a page is a closed surface and Tab at
/// its end has nowhere else to go, where the result list's Down key must stop
/// at the last row.
fn page_focus_step(ring: &[u32], from: u32, forward: bool) -> u32 {
    if ring.is_empty() {
        return 0;
    }

    let at = ring.iter().position(|node| *node == from).unwrap_or(0);
    let step = if forward { 1 } else { ring.len() - 1 };
    ring[(at + step) % ring.len()]
}

/// Reports this frame's keystrokes to the plugin (spec 32.5).
///
/// Read out of the accumulated egui events rather than translated from window
/// key events, so the headless frame builder answers a keystroke exactly as the
/// window does. The keys the host reserves are already gone by here: `draw_page`
/// consumed Escape and [`page_focus`] consumed Tab, and a consumed key is not
/// in this list.
fn page_keyboard(ui: &egui::Ui, page: &PageSurface, focus: u32, commands: &mut Vec<UiCommand>) {
    let editing = page
        .frame
        .node(focus)
        .is_some_and(|node| node.role == NodeRole::TextField);
    ui.input(|state| {
        for event in &state.events {
            match event {
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    let mut report = page_event(PageInputKind::KeyPressed, focus);
                    report.key = key_spelling(*key);
                    report.ctrl = modifiers.ctrl;
                    report.shift = modifiers.shift;
                    report.alt = modifiers.alt;
                    commands.push(UiCommand::PageInput(report));
                }
                // Typed text is only ever an edit, so it crosses the boundary
                // only while the keyboard is in a field that can hold one.
                // Anywhere else it is swallowed: a keystroke that lands nowhere
                // is better than one silently editing a field the user cannot
                // see.
                egui::Event::Text(text) if editing && !text.is_empty() => {
                    let mut report = page_event(PageInputKind::TextInput, focus);
                    report.text.clone_from(text);
                    commands.push(UiCommand::PageInput(report));
                }
                _ => {}
            }
        }
    });
}

/// How the host spells a key for a plugin (spec 32.5): `Enter`, `ArrowDown`,
/// `A`.
///
/// `egui::Key`'s variant names are already exactly that spelling, so they are
/// what crosses the boundary. `Key::name` deliberately is not used: it
/// shortens `ArrowDown` to `Down`, which is a different word from the one the
/// protocol documents, and a plugin matching on the documented name would
/// never fire. `page_keys_are_spelled_the_way_the_protocol_documents` pins the
/// three spellings the protocol gives as examples, so an egui upgrade that
/// renamed a variant fails a test rather than silently changing the wire.
fn key_spelling(key: egui::Key) -> String {
    format!("{key:?}")
}

/// Draws the settings surface (spec 6.3).
///
/// Every row is host-supplied, including the labels, so the renderer decides
/// nothing about the configuration and a key the host stops publishing simply
/// stops appearing. The quit control lives here because this is the one
/// surface a user goes looking for when they want the launcher to stop, and
/// until now there was nowhere to ask.
fn draw_settings(
    ui: &mut egui::Ui,
    model: &ViewModel,
    commands: &mut Vec<UiCommand>,
    colors: &theme::Palette,
) {
    Frame::default()
        .fill(colors.surface)
        .rounding(Rounding::same(colors.metrics.radius_medium))
        .inner_margin(Margin::same(colors.metrics.space_3))
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width());
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            let scope_id = egui::Id::new("crikey-settings-focus-scope");
            let scope = (
                model.navigation.settings_management.view.map(crate::ViewId::get),
                model.navigation.settings_management.query_reset,
            );
            if ui.data(|data| data.get_temp::<(Option<u64>, u64)>(scope_id)) != Some(scope) {
                ui.data_mut(|data| {
                    data.remove::<String>(egui::Id::new("crikey-settings-honoured-focus"));
                    data.insert_temp(scope_id, scope);
                });
            }
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Settings")
                        .size(colors.metrics.text_label)
                        .strong()
                        .color(colors.text),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if navigation_button(ui, model, "Back", crate::navigation::NavigationAction::Cancel)
                        .clicked()
                    {
                        commands.push(UiCommand::CloseSettings);
                    }
                });
            });
            ui.add_space(colors.metrics.space_2);
            let category = model.navigation.settings_management.category;
            if model.settings_focus.as_deref().is_none_or(|focus| {
                !focus
                    .strip_prefix("record:")
                    .unwrap_or(focus)
                    .starts_with("command:")
            }) {
                ui.data_mut(|data| {
                    data.remove::<(Option<u64>, String)>(egui::Id::new("settings-command-focus-honoured"))
                });
            }
            crate::settings_management::draw_categories(ui, &model.navigation.settings_management, commands);
            ui.add_space(colors.metrics.space_2);
            // Only the body scrolls. The Back header and Quit footer remain
            // reachable regardless of report length or editor content.
            let quit_height = ui.spacing().interact_size.y + colors.metrics.space_2 + colors.metrics.space_1;
            egui::ScrollArea::vertical()
                .id_salt("settings-scroll")
                .max_height((ui.available_height() - quit_height).max(0.0))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let applied = resolved_appearance(ui.ctx());
                    ui.small(match (applied.status, applied.theme) {
                        (crate::appearance::ThemeStatus::SystemFallback, _) => {
                            "Applied appearance: Dark · system theme unavailable; using dark fallback"
                        }
                        (_, crate::appearance::ResolvedTheme::Light) => "Applied appearance: Light",
                        (_, crate::appearance::ResolvedTheme::Dark) => "Applied appearance: Dark",
                    });
                    if let Some(reason) = &model.navigation.unavailable {
                        ui.add(egui::Label::new(reason).wrap());
                    }
                    egui::CollapsingHeader::new("Applied navigation shortcuts")
                        .id_salt("applied-navigation-shortcuts")
                        .show(ui, |ui| {
                            let navigation = ui
                                .ctx()
                                .data(|data| {
                                    data.get_temp::<Arc<crate::navigation::CompiledNavigation>>(
                                        navigation_id(),
                                    )
                                })
                                .expect("launcher context owns compiled navigation");
                            let viewport_width = ui.available_width().min(ui.clip_rect().width()).max(0.0);
                            let action_width = (viewport_width * 0.42)
                                .clamp(colors.metrics.scaled(140.0), colors.metrics.scaled(200.0));
                            let table_width = viewport_width.max(620.0 * colors.metrics.scale);
                            let chord_width = table_width - action_width - ui.spacing().item_spacing.x;
                            let row_height = ui.spacing().interact_size.y;
                            egui::ScrollArea::horizontal()
                                .id_salt("applied-navigation-values")
                                .max_width(viewport_width)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.set_width(table_width);
                                    for binding in navigation.bindings() {
                                        ui.horizontal(|ui| {
                                            ui.allocate_ui_with_layout(
                                                vec2(action_width, row_height),
                                                Layout::left_to_right(Align::Center),
                                                |ui| {
                                                    ui.set_min_size(vec2(action_width, row_height));
                                                    ui.add(egui::Label::new(binding.action.name()).truncate())
                                                },
                                            )
                                            .inner
                                            .on_hover_text(binding.action.name());
                                            ui.allocate_ui_with_layout(
                                                vec2(chord_width, row_height),
                                                Layout::left_to_right(Align::Center),
                                                |ui| {
                                                    ui.set_min_size(vec2(chord_width, row_height));
                                                    ui.add(egui::Label::new(binding.hint.as_str()).truncate())
                                                },
                                            )
                                            .inner
                                            .on_hover_text(binding.hint.as_str());
                                        });
                                    }
                                });
                        });
                    crate::settings_management::draw(
                        ui,
                        &model.navigation.settings_management,
                        &model.setting_edits,
                        model.settings_focus.as_deref(),
                        commands,
                    );
                    if category.shows(crate::settings_management::Category::PrivacyHistory)
                        && ui.button("Clear query history").clicked()
                    {
                        commands.push(UiCommand::ClearQueryHistory);
                    }
                    if category.shows(crate::settings_management::Category::Shortcuts) {
                        let search_id = egui::Id::new("shortcut-settings-search");
                        let command_focus = model
                            .settings_focus
                            .as_deref()
                            .map(|focus| focus.strip_prefix("record:").unwrap_or(focus))
                            .filter(|focus| focus.starts_with("command:"));
                        let reveal_command = command_focus.is_some_and(|focus| {
                            let id = egui::Id::new("settings-command-focus-honoured");
                            let mut honoured = ui
                                .data_mut(|data| data.remove_temp::<(Option<u64>, String)>(id))
                                .unwrap_or_default();
                            let view = model.navigation.settings_management.view.map(crate::ViewId::get);
                            let changed = honoured.0 != view || honoured.1 != focus;
                            if changed {
                                honoured.0 = view;
                                honoured.1.clear();
                                honoured.1.push_str(focus);
                            }
                            ui.data_mut(|data| data.insert_temp(id, honoured));
                            changed
                        });
                        if reveal_command {
                            ui.data_mut(|data| data.remove::<String>(search_id));
                        }
                        let mut shortcut_search = ui
                            .data(|data| data.get_temp::<String>(search_id))
                            .unwrap_or_default();
                        ui.add(
                            TextEdit::singleline(&mut shortcut_search)
                                .hint_text("Search Shortcuts by command, alias, or key"),
                        );
                        ui.data_mut(|data| data.insert_temp(search_id, shortcut_search.clone()));
                        let shortcut_search = shortcut_search.to_lowercase();
                        let mut command_settings = |ui: &mut egui::Ui| {
                            if model.command_management.is_empty() {
                                ui.label("No declared or saved commands.");
                            }
                            egui::ScrollArea::vertical()
                                .id_salt("all-command-management")
                                .max_height(320.0)
                                .show(ui, |ui| {
                                    for row in model.command_management.iter() {
                                        if !shortcut_search.is_empty()
                                            && !row.label.to_lowercase().contains(&shortcut_search)
                                            && !row.description.to_lowercase().contains(&shortcut_search)
                                            && !row.command_state.as_ref().is_some_and(|state| {
                                                state.aliases.iter().any(|alias| {
                                                    alias.to_lowercase().contains(&shortcut_search)
                                                }) || state.hotkey.as_ref().is_some_and(|hotkey| {
                                                    hotkey.to_lowercase().contains(&shortcut_search)
                                                })
                                            })
                                        {
                                            continue;
                                        }
                                        let crate::ActionTarget::Command(reference) = &row.target else {
                                            continue;
                                        };
                                        let focused = command_focus.is_some_and(|focus| {
                                            focus == crate::command_edit_key(reference, false)
                                                || focus == crate::command_edit_key(reference, true)
                                        });
                                        let shown = egui::CollapsingHeader::new(format!(
                                            "{} — {} / {}",
                                            row.label, reference.provider_id.0, reference.command_id
                                        ))
                                        .id_salt(("configure-command", &row.target))
                                        .open(focused.then_some(true))
                                        .show(ui, |ui| {
                                            action_render::draw_command_controls(
                                                ui, row, model, commands, false, colors,
                                            )
                                        });
                                        if focused && reveal_command {
                                            shown.header_response.scroll_to_me(Some(Align::TOP));
                                        }
                                    }
                                });
                        };
                        if category == crate::settings_management::Category::Shortcuts {
                            ui.heading("Shortcuts / Configure Commands");
                            command_settings(ui);
                        } else {
                            egui::CollapsingHeader::new("Shortcuts / Configure Commands")
                                .id_salt("configure-commands")
                                .show(ui, command_settings);
                        }
                    }
                    if model.settings.is_empty()
                        && model.navigation.settings_management.schema == 0
                        && category == crate::settings_management::Category::All
                    {
                        ui.label(
                            RichText::new("The launcher host published no settings.")
                                .size(colors.metrics.text_small)
                                .color(colors.text_muted),
                        );
                    }
                    for row in model.settings.iter().filter(|_| {
                        model.navigation.settings_management.schema == 0
                            && category == crate::settings_management::Category::All
                    }) {
                        draw_setting_row(
                            ui,
                            row,
                            &model.setting_edits,
                            model.settings_focus.as_deref(),
                            commands,
                            colors,
                        );
                        ui.add_space(colors.metrics.space_1);
                    }
                    ui.add_space(colors.metrics.space_2);
                    if let Some(hint) = commit_hint(&model.settings) {
                        ui.label(
                            RichText::new(hint)
                                .size(colors.metrics.text_small)
                                .color(colors.text_muted),
                        );
                    }
                });
            ui.add_space(colors.metrics.space_2);
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Quit CriKey").clicked() {
                        commands.push(UiCommand::Quit);
                    }
                });
            });
        });
}

/// How the sheet says an edit is committed, for the controls it is actually
/// showing.
///
/// The two controls commit differently -- a switch the moment it moves, an
/// editor on Enter or Save -- so one sentence cannot describe both without
/// being wrong about one of them. It used to read "Enter or Save commits an
/// edit", which told a user of a switch to press a key that does nothing and
/// implied their click had not counted.
///
/// Tailored to the rows rather than listing every rule always: a sheet of
/// switches that explained Enter is noise, and noise in a legend is what
/// teaches people to stop reading legends. `None` when there is nothing to
/// commit, where the empty-state sentence above has already said so.
fn commit_hint(settings: &[SettingRow]) -> Option<&'static str> {
    if settings
        .iter()
        .any(|row| matches!(row.control, SettingControl::Choice { .. }))
    {
        return Some("Choose a value, then Save; Enter or Save commits text edits");
    }
    let switches = settings
        .iter()
        .any(|row| matches!(row.control, SettingControl::Toggle { .. }));
    let editors = settings
        .iter()
        .any(|row| matches!(row.control, SettingControl::Text));
    match (switches, editors) {
        (true, true) => Some("Switches apply at once   Enter or Save commits a typed edit"),
        (true, false) => Some("Switches apply at once"),
        (false, true) => Some("Enter or Save commits an edit"),
        (false, false) => None,
    }
}

#[derive(Debug, Clone)]
struct PendingSettingEdit {
    request_id: u64,
    value: Arc<str>,
    revision: u64,
}

#[derive(Debug, Clone, Default)]
struct SettingDraftState {
    revision: u64,
    pending: Option<PendingSettingEdit>,
}

/// One editable setting.
///
/// A draft survives publication, pending work and failures. Only a matching
/// successful request clears its submitted revision; edits made while that
/// request was pending remain independent drafts.
fn draw_setting_row(
    ui: &mut egui::Ui,
    row: &SettingRow,
    outcomes: &[crate::SettingEditOutcome],
    focus_key: Option<&str>,
    commands: &mut Vec<UiCommand>,
    colors: &theme::Palette,
) {
    let draft_id = egui::Id::new(("crikey-setting-draft", row.key.as_str()));
    let state_id = draft_id.with("state");
    let mut state = ui
        .data(|data| data.get_temp::<SettingDraftState>(state_id))
        .unwrap_or_default();
    let capture_id = state_id.with("capture");
    if let Some(captured) = outcomes
        .iter()
        .find(|outcome| outcome.key == format!("capture:{}", row.key))
    {
        let seen = ui.data(|data| data.get_temp::<u64>(capture_id)).unwrap_or(0);
        if captured.request_id > seen {
            state.revision = state
                .revision
                .checked_add(1)
                .expect("shortcut draft revision exhausted");
            ui.data_mut(|data| {
                data.insert_temp(draft_id, captured.value.clone());
                data.insert_temp(capture_id, captured.request_id);
            });
        }
    }
    if let Some(pending) = &state.pending {
        if let Some(outcome) = outcomes.iter().find(|outcome| {
            outcome.request_id == pending.request_id
                && outcome.key == row.key
                && outcome.value == pending.value.as_ref()
        }) {
            if outcome.status == crate::SettingEditStatus::Saved && state.revision == pending.revision {
                ui.data_mut(|data| data.remove::<String>(draft_id));
                state = SettingDraftState::default();
            } else {
                state.pending = None;
            }
        }
    }
    let stored = ui.data(|data| data.get_temp::<String>(draft_id));
    let has_draft = stored.is_some();
    let mut draft = stored.unwrap_or_else(|| row.value.clone());
    let mut committed = false;
    let mut cancelled = false;
    ui.vertical(|ui| {
        ui.vertical(|ui| {
            ui.label(
                RichText::new(&row.label)
                    .size(colors.metrics.text_body)
                    .color(colors.text),
            );
            ui.label(
                RichText::new(format!("{}  ({})", row.key, row.source))
                    .size(colors.metrics.text_small)
                    .color(colors.text_muted),
            );
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if let SettingControl::Choice { options } = row.control {
                let selected = options.iter().find(|(value, _)| *value == draft.as_str());
                let response = egui::ComboBox::from_id_salt(("setting-choice", &row.key))
                    .selected_text(selected.map_or(row.value.as_str(), |(_, label)| *label))
                    .width(160.0_f32.min(ui.available_width()))
                    .show_ui(ui, |ui| {
                        for &(value, label) in options {
                            if ui.selectable_label(draft.as_str() == value, label).clicked()
                                && draft.as_str() != value
                            {
                                draft.clear();
                                draft.push_str(value);
                                ui.close_menu();
                                state.revision = state
                                    .revision
                                    .checked_add(1)
                                    .expect("setting draft revision exhausted");
                                ui.data_mut(|data| data.insert_temp(draft_id, draft.clone()));
                            }
                        }
                    });
                focus_once(ui, &response.response, row, focus_key);
            }
            if let SettingControl::Toggle { on } = row.control {
                // No draft and no Save: a switch has no half-typed state to
                // keep, so it commits the moment it moves. Offering a Save
                // beside it would imply the click had not counted yet.
                let mut switched = on;
                let response = draw_switch(ui, &mut switched, colors);
                focus_once(ui, &response, row, focus_key);
                if response.changed() {
                    commands.push(UiCommand::SetSetting {
                        request_id: crate::next_setting_edit_id(),
                        key: row.key.clone(),
                        // The two words the host validates. A switch cannot
                        // produce anything else, which is the point of it.
                        value: if switched { "true" } else { "false" }.to_owned(),
                    });
                }
                return;
            }
            if ui.button("Save").clicked() {
                committed = true;
            }
            if ui
                .add_enabled(has_draft, egui::Button::new("Cancel edit"))
                .clicked()
            {
                cancelled = true;
            }
            if state.pending.is_some() {
                ui.small("Saving…");
            }
            if row.key == "launcher.activation-hotkey" && ui.button("Record").clicked() {
                commands.push(UiCommand::BeginShortcutCapture(row.key.clone()));
            }
            if matches!(row.control, SettingControl::Text) {
                // TextEdit may consume Return; retain its presence before dispatch.
                let enter_pressed = ui.input(|input| input.key_pressed(egui::Key::Enter));
                let response = ui.add(
                    TextEdit::singleline(&mut draft)
                        .id(draft_id.with("editor"))
                        .desired_width((colors.metrics.space_8 * 6.0).min(ui.available_width()).max(24.0))
                        .char_limit(if row.key == "launcher.navigation-bindings" {
                            8192
                        } else {
                            4096
                        }),
                );
                focus_once(ui, &response, row, focus_key);
                if response.changed() {
                    state.revision = state
                        .revision
                        .checked_add(1)
                        .expect("setting draft revision exhausted");
                    ui.data_mut(|data| data.insert_temp(draft_id, draft.clone()));
                }
                if response.lost_focus() && enter_pressed {
                    committed = true;
                }
            }
        });
    });
    if cancelled {
        ui.data_mut(|data| {
            data.remove::<String>(draft_id);
            data.remove::<SettingDraftState>(state_id);
        });
        return;
    }
    if committed {
        let request_id = crate::next_setting_edit_id();
        state.pending = Some(PendingSettingEdit {
            request_id,
            value: Arc::from(draft.as_str()),
            revision: state.revision,
        });
        commands.push(UiCommand::SetSetting {
            request_id,
            key: row.key.clone(),
            value: draft.clone(),
        });
        ui.data_mut(|data| data.insert_temp(draft_id, draft));
    }
    if matches!(row.control, SettingControl::Text | SettingControl::Choice { .. }) {
        ui.data_mut(|data| data.insert_temp(state_id, state));
    }
}

/// A switch: a track with a knob at one end, the width of a short word.
///
/// Drawn rather than taken from egui, because the stock checkbox is an empty
/// box on a dark sheet. Its *off* state came out as a rounded square barely a
/// shade from the surface behind it -- no visible control at all, which is a
/// worse affordance than the text field this replaced, and the shipped
/// screenshot is what showed it. A switch reads as a switch in both positions:
/// the track changes colour, and the knob moves.
///
/// Answers the pointer and the keyboard alike. It takes focus, so a row the
/// host focused is operable with the space bar, and it paints a ring when it
/// has the keyboard -- a launcher this keyboard-driven cannot have a control
/// whose focus is invisible.
fn draw_switch(ui: &mut egui::Ui, on: &mut bool, colors: &theme::Palette) -> egui::Response {
    // Two thirds of a control tall and twice that wide: enough to read as a
    // track with travel in it, and no taller than the row it sits in.
    let height = colors.metrics.footer_height;
    let size = vec2(height * 2.0, height);
    let (rect, mut response) = ui.allocate_exact_size(size, egui::Sense::click());
    if response.clicked() || (response.has_focus() && ui.input(|input| input.key_pressed(egui::Key::Space))) {
        *on = !*on;
        // Marked by hand because the flip may come from the keyboard, which
        // `allocate_exact_size` has no way to know changed anything.
        response.mark_changed();
    }
    if !ui.is_rect_visible(rect) {
        return response;
    }

    let radius = rect.height() / 2.0;
    // The accent for on, the tier below the sheet for off: both are a step from
    // the surface, so neither position is the absence of a control.
    let track = if *on { colors.accent_soft } else { colors.input };
    let painter = ui.painter();
    painter.rect_filled(rect, Rounding::same(radius), track);
    if response.has_focus() {
        painter.rect_stroke(rect, Rounding::same(radius), Stroke::new(1.0, colors.accent));
    }
    let travel = rect.width() - rect.height();
    let centre = egui::pos2(
        rect.left() + radius + if *on { travel } else { 0.0 },
        rect.center().y,
    );
    // The knob carries the state as well as the track does, so the switch
    // survives a palette where the two track colours are close.
    let knob = if *on { colors.accent } else { colors.text_muted };
    painter.circle_filled(centre, radius - 2.0, knob);
    response
}

/// Gives `response` the keyboard when the host asked for this row, once.
///
/// Honoured once per request rather than on every frame: repeating it would
/// pin the keyboard to this row and leave the user unable to reach any other.
/// Shared by both controls, because a switch the host focused has to answer
/// the space bar exactly as an editor answers typing -- a settings surface
/// that can only be operated with the mouse is not one this launcher ships.
fn focus_once(ui: &egui::Ui, response: &egui::Response, row: &SettingRow, focus_key: Option<&str>) {
    if focus_key != Some(row.key.as_str()) {
        return;
    }
    let honoured_id = egui::Id::new("crikey-settings-honoured-focus");
    let mut honoured = ui
        .data_mut(|data| data.remove_temp::<String>(honoured_id))
        .unwrap_or_default();
    if honoured != row.key {
        response.request_focus();
        honoured.clear();
        honoured.push_str(&row.key);
    }
    ui.data_mut(|data| data.insert_temp(honoured_id, honoured));
}

/// The vertical room [`draw_status`] needs, in logical pixels: one status row,
/// which is [`theme::CONTROL_HEIGHT`] tall because the `Settings`
/// button's `interact_size` decides the row's height rather than the small
/// text beside it.
///
/// There is no rule above it any more. The footer used to open with a
/// `Separator` drawn edge to edge, which is a border across the one part of
/// the window that should recede; the spacing above it already says the
/// same thing.
///
/// [`draw_results`] subtracts this from the room the result list may take, so
/// it must be the room the footer actually occupies rather than an estimate of
/// it. Measured, not guessed:
/// `a_clamped_window_still_leaves_the_status_line_room_to_be_read` lays a
/// clamped frame out and fails if the status row stops matching this, which is
/// what let a 120-result list push the "120 results" line off the bottom of
/// the window.
#[cfg(test)]
const STATUS_BLOCK_HEIGHT: f32 = theme::FOOTER_HEIGHT;

fn bounded_text(
    ui: &mut egui::Ui,
    text: RichText,
    width: f32,
    height: f32,
    sense: egui::Sense,
) -> egui::Response {
    let width = width.max(0.0).min(ui.available_width().max(0.0));
    let (rect, allocation) = ui.allocate_exact_size(vec2(width, height), egui::Sense::hover());
    let response = ui.interact(rect, allocation.id.with("bounded-text"), sense);
    let clip = ui.clip_rect().intersect(rect);
    // egui 0.29's GalleyCache rounds wrap widths to whole logical points,
    // regardless of DPI. Round inward first so truncation stays in its slot.
    let text_width = clip.width().max(0.0).floor();
    let galley = egui::WidgetText::from(text).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        text_width,
        TextStyle::Small,
    );
    let centered = rect.center() - galley.size() / 2.0;
    let position = egui::pos2(
        centered
            .x
            .max(clip.left())
            .min((clip.right() - galley.size().x).max(clip.left())),
        centered
            .y
            .max(clip.top())
            .min((clip.bottom() - galley.size().y).max(clip.top())),
    );
    ui.painter()
        .with_clip_rect(clip)
        .galley(position, galley, ui.visuals().text_color());
    response
}

fn draw_status(ui: &mut egui::Ui, model: &ViewModel, commands: &mut Vec<UiCommand>, colors: &theme::Palette) {
    ui.spacing_mut().interact_size.y = colors.metrics.footer_height;
    let web_page = model.page.as_ref().is_some_and(|page| page.frame.web.is_some());
    if web_page {
        ui.memory_mut(|memory| {
            if let Some(focused) = memory.focused() {
                memory.surrender_focus(focused);
            }
        });
    }
    let available = ui.available_rect_before_wrap().intersect(ui.clip_rect());
    let (allocated, _) = ui.allocate_exact_size(
        vec2(available.width().max(0.0), colors.metrics.footer_height),
        egui::Sense::hover(),
    );
    let rect = egui::Rect::from_min_size(
        egui::pos2(available.left(), allocated.top()),
        vec2(available.width().max(0.0), colors.metrics.footer_height),
    )
    .intersect(ui.clip_rect());
    let status_width = if model.page.is_some() || model.pending_plugins {
        colors.metrics.scaled(180.0).min(rect.width() * 0.4)
    } else if !model.query.is_empty() {
        colors.metrics.scaled(90.0).min(rect.width() * 0.25)
    } else {
        0.0
    };
    let status_gap = if status_width > 0.0 {
        ui.spacing().item_spacing.x
    } else {
        0.0
    };
    let controls_rect = egui::Rect::from_min_max(
        egui::pos2(
            (rect.left() + status_width + status_gap).min(rect.right()),
            rect.top(),
        ),
        rect.max,
    );
    let status_rect = egui::Rect::from_min_size(rect.min, vec2(status_width, rect.height()));
    let mut status = ui.new_child(
        UiBuilder::new()
            .id_salt("footer-status")
            .max_rect(status_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    status.set_clip_rect(status_rect);
    let mut controls = ui.new_child(
        UiBuilder::new()
            .id_salt("footer-controls")
            .max_rect(controls_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    controls.set_clip_rect(controls_rect);
    let ui = &mut controls;
    // Mandatory controls claim their bounded space before any optional hint.
    let settings = bounded_text(
        ui,
        RichText::new("Settings").small().color(colors.text),
        colors.metrics.scaled(58.0),
        colors.metrics.footer_height,
        egui::Sense {
            focusable: !web_page,
            ..egui::Sense::click()
        },
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .on_hover_text(if web_page {
        "Open Settings"
    } else {
        "Open Settings (Ctrl+,)"
    });
    if settings.hovered() {
        ui.painter().line_segment(
            [settings.rect.left_bottom(), settings.rect.right_bottom()],
            Stroke::new(1.0, colors.text),
        );
    }
    if settings.clicked() {
        commands.push(UiCommand::OpenSettings);
    }
    if model.page.as_ref().is_some_and(|page| page.stale) {
        bounded_text(
            ui,
            RichText::new("Waiting for the plugin")
                .small()
                .color(colors.warning),
            colors.metrics.scaled(140.0),
            colors.metrics.footer_height,
            egui::Sense::hover(),
        )
        .on_hover_text("Waiting for the plugin");
    }
    let result_controls = !model.settings_open
        && model.page.is_none()
        && !model.rows.is_empty()
        && model.navigation.inline_arguments.is_none();
    if result_controls {
        if bounded_text(
            ui,
            RichText::new("Actions").small(),
            colors.metrics.scaled(48.0),
            colors.metrics.footer_height,
            egui::Sense::click(),
        )
        .on_hover_text("Discover actions")
        .clicked()
        {
            commands.push(UiCommand::ShowActions);
        }
        let form_submit = model.navigation.standard.as_ref().and_then(|surface| {
            let crikey_core::structured_view::StandardView::Form(form) = &surface.descriptor.view else {
                return None;
            };
            Some((surface, &form.submit))
        });
        let primary = model.rows.get(model.selected).filter(|row| {
            form_submit.is_some() || row.has_primary_action() || actionless_primary(row, model)
        });
        if let Some(row) = primary {
            let label = if let Some((surface, submit)) = form_submit {
                submit
                    .action
                    .as_ref()
                    .and_then(|action| surface.descriptor.definition(&submit.target)?.action(action))
                    .map_or("Run", |action| action.label.as_str())
            } else if matches!(row.target, crate::ActionTarget::Command(_)) {
                "Invoke Command"
            } else {
                row.default_action
                    .as_ref()
                    .map_or("Run", |action| action.label.as_str())
            };
            let width = colors.metrics.scaled(110.0).min(ui.available_width()).max(0.0);
            if bounded_text(
                ui,
                RichText::new(label).small(),
                width,
                colors.metrics.footer_height,
                egui::Sense::click(),
            )
            .on_hover_text(label)
            .clicked()
            {
                if let Some(command) = root_primary_command(row, model) {
                    commands.push(command);
                }
            }
        }
        let navigation = ui
            .ctx()
            .data(|data| data.get_temp::<Arc<crate::navigation::CompiledNavigation>>(navigation_id()))
            .expect("launcher context owns compiled navigation");
        let route = navigation_context(model, navigation_owner(ui.ctx(), Some(model)), false);
        let actions = [
            Some(crate::navigation::NavigationAction::ShowActions),
            (primary.is_some() && model.action_panel.is_none())
                .then_some(crate::navigation::NavigationAction::Activate),
        ];
        let count = actions
            .iter()
            .flatten()
            .filter(|action| navigation.hints(**action, route).next().is_some())
            .count();
        if count != 0 {
            let width = ((ui.available_width()
                - ui.spacing().item_spacing.x * count.saturating_sub(1) as f32)
                .max(0.0)
                / count as f32)
                .min(colors.metrics.scaled(140.0));
            if width >= colors.metrics.scaled(12.0) {
                for action in actions.into_iter().flatten() {
                    if let Some(hint) = navigation.hints(action, route).next() {
                        bounded_text(
                            ui,
                            RichText::new(hint).small(),
                            width,
                            colors.metrics.footer_height,
                            egui::Sense::hover(),
                        )
                        .on_hover_text(hint);
                    }
                }
            }
        }
    } else if model.show_hints {
        if web_page || model.settings_open {
            if web_page {
                // These keys belong to the web transport, not host navigation.
                let legend = "Tab navigate page   Esc close page";
                ui.add(egui::Label::new(RichText::new(legend).small()).truncate())
                    .on_hover_text(legend);
            } else {
                draw_navigation_hint(ui, model, crate::navigation::NavigationAction::Cancel);
                ui.small("close settings");
            }
        } else if model.page.is_none() {
            draw_navigation_hint(ui, model, crate::navigation::NavigationAction::Next);
            ui.small("navigate");
            draw_navigation_hint(ui, model, crate::navigation::NavigationAction::Complete);
            ui.small("complete");
            draw_navigation_hint(ui, model, crate::navigation::NavigationAction::Cancel);
            ui.small("cancel");
        }
    }
    // Status occupies a separate bounded left slot, never a control's space.
    if status_width > 0.0 {
        let ui = &mut status;
        if let Some(page) = &model.page {
            let title = if page.frame.title.is_empty() {
                page.page_id.as_str()
            } else {
                page.frame.title.as_str()
            };
            let gap = ui.spacing().item_spacing.x;
            let spinner_width = if page.stale {
                colors.metrics.footer_height + gap
            } else {
                0.0
            };
            let content_width = (ui.available_width() - spinner_width).max(0.0);
            let title_width = if page.plugin_name.is_empty() {
                content_width
            } else {
                (content_width - gap).max(0.0) * 0.6
            };
            bounded_text(
                ui,
                RichText::new(title).small().color(colors.text),
                title_width,
                colors.metrics.footer_height,
                egui::Sense::hover(),
            )
            .on_hover_text(title);
            if !page.plugin_name.is_empty() {
                bounded_text(
                    ui,
                    RichText::new(&page.plugin_name).small().color(colors.text_muted),
                    (content_width - title_width - gap).max(0.0),
                    colors.metrics.footer_height,
                    egui::Sense::hover(),
                )
                .on_hover_text(&page.plugin_name);
            }
            if page.stale {
                ui.add(egui::Spinner::new().size(colors.metrics.footer_height))
                    .on_hover_text("Waiting for plugin");
            }
        } else if model.pending_plugins {
            ui.add(egui::Spinner::new().size(colors.metrics.footer_height));
            ui.add(
                egui::Label::new(
                    RichText::new("Providers are still responding")
                        .small()
                        .color(colors.warning),
                )
                .truncate(),
            )
            .on_hover_text("Providers are still responding");
        } else {
            let count = model.rows.len();
            let suffix = if count == 1 { "result" } else { "results" };
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{count} {suffix}"))
                        .small()
                        .color(colors.text_muted),
                )
                .truncate(),
            );
        }
    }
}
/// What the window is cleared to underneath everything the launcher draws.
///
/// `shaped` is whether the surface can carry alpha. When it can, the clear is
/// nothing at all, so the corners outside the launcher's rounded silhouette
/// show the desktop. When it cannot, clearing to nothing would present as
/// solid black, so the canvas colour is used instead and the window reads as
/// the square it is being forced to be.
fn clear_color(shaped: bool, colors: &theme::Palette) -> wgpu::Color {
    // A surface carrying alpha is composited premultiplied, where the colour
    // channels are already scaled by alpha: at alpha zero every other channel
    // must be zero too, or the desktop showing through gets the canvas colour
    // added on top of it instead of being left alone.
    if shaped {
        return wgpu::Color::TRANSPARENT;
    }

    let [red, green, blue, alpha] = colors.canvas.to_array();
    const BYTE_MAX: f64 = u8::MAX as f64;
    wgpu::Color {
        r: f64::from(red) / BYTE_MAX,
        g: f64::from(green) / BYTE_MAX,
        b: f64::from(blue) / BYTE_MAX,
        a: f64::from(alpha) / BYTE_MAX,
    }
}

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod transparency_tests {
    use super::*;

    #[test]
    fn frame_builder_uses_the_selected_canvas_fill() {
        fn contains_fill(shape: &egui::Shape, fill: egui::Color32) -> bool {
            match shape {
                egui::Shape::Rect(rect) => rect.fill == fill,
                egui::Shape::Vec(shapes) => shapes.iter().any(|shape| contains_fill(shape, fill)),
                _ => false,
            }
        }

        let model = ViewModel {
            view: None,
            input_receipt: None,
            generation: crikey_core::Generation::ZERO,
            query: String::new(),
            rows: Arc::default(),
            selected: 0,
            root_selection_revision: 0,
            pending_plugins: false,
            action_panel: None,
            settings_open: false,
            settings: Arc::default(),
            setting_edits: Arc::default(),
            command_management: Arc::default(),
            settings_focus: None,
            page: None,
            show_hints: true,
            rounded_corners: true,
            preview: Default::default(),
            navigation: Default::default(),
        };
        let input = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(720.0, 520.0),
            )),
            ..Default::default()
        };

        let opaque = build_launcher_frame_with_transparency(
            &create_launcher_context(),
            input.clone(),
            &model,
            false,
            false,
            &mut crate::typed_input::TypedEditor::default(),
            &mut Vec::new(),
        );
        let transparent = build_launcher_frame_with_transparency(
            &create_launcher_context(),
            input,
            &model,
            true,
            false,
            &mut crate::typed_input::TypedEditor::default(),
            &mut Vec::new(),
        );
        let colors = &crate::appearance::ResolvedAppearance::default().palette;

        assert!(opaque
            .output
            .shapes
            .iter()
            .any(|clipped| contains_fill(&clipped.shape, colors.canvas)));
        assert!(transparent
            .output
            .shapes
            .iter()
            .any(|clipped| contains_fill(&clipped.shape, egui::Color32::TRANSPARENT)));
    }

    /// The clear is what the launcher's corners are left showing, so a surface
    /// that cannot blend has to be cleared to the canvas rather than to
    /// nothing.
    #[test]
    fn an_unshaped_surface_is_cleared_to_the_canvas_rather_than_to_nothing() {
        let squared = clear_color(false, &crate::appearance::ResolvedAppearance::default().palette);
        let canvas = crate::appearance::ResolvedAppearance::default().palette.canvas;
        assert_eq!(squared.a, 1.0);
        assert_eq!(squared.r, f64::from(canvas.r()) / 255.0);

        // Premultiplied compositing adds the clear colour straight onto the
        // desktop, so the pixels outside the shape must be zero in every
        // channel and not merely zero in alpha.
        assert_eq!(
            clear_color(true, &crate::appearance::ResolvedAppearance::default().palette),
            wgpu::Color::TRANSPARENT
        );
    }

    #[test]
    fn a_pasted_line_break_cannot_reach_the_query() {
        let mut pasted = "first\r\nsecond\nthird".to_owned();
        let characters = pasted.chars().count();

        flatten_line_breaks(&mut pasted);

        assert_eq!(pasted, "first  second third");
        // One space per break keeps every later character at the offset the
        // text cursor already points at.
        assert_eq!(pasted.chars().count(), characters);

        let mut clean = "already one line".to_owned();
        flatten_line_breaks(&mut clean);
        assert_eq!(clean, "already one line");
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    fn image_frame() -> (
        ViewModel,
        std::sync::Weak<crate::PreparedPreview>,
        std::sync::Weak<crikey_core::PreviewContent>,
    ) {
        let content = Arc::new(crikey_core::PreviewContent {
            text: Some(crikey_core::PreviewText::Plain("Current session image".into())),
            image: Some(crikey_core::PreviewImage {
                width: 2,
                height: 1,
                rgba: vec![17, 81, 203, 255, 17, 81, 203, 255],
            }),
            ..Default::default()
        });
        let pixels = Arc::downgrade(&content);
        let prepared = Arc::new(crate::prepare_preview(content).unwrap());
        let weak = Arc::downgrade(&prepared);
        let mut host = crate::LauncherViewModel::new();
        host.activate();
        host.apply(UiCommand::SetQuery("image".into()));
        host.begin_generation(crikey_core::Generation::from_raw(4));
        host.publish(
            crikey_core::Generation::from_raw(4),
            vec![ResultRow {
                target: crate::ActionTarget::Result {
                    owner: crikey_core::PluginId("lifecycle-image-fixture".into()),
                    item: crikey_core::ItemId("image".into()),
                },
                source: Some(crate::ResultSource {
                    owner: crikey_core::PluginId("lifecycle-image-fixture".into()),
                    item: crikey_core::ItemId("image".into()),
                    kind: crate::ResultSourceKind::Ordinary,
                }),
                command_state: None,
                label: "Image".into(),
                description: String::new(),
                icon_reference: None,
                icon: None,
                category: String::new(),
                plugin_name: String::new(),
                highlights: Vec::new(),
                argument_hint: None,
                status: None,
                default_action: None,
                alternate_actions: Vec::new(),
                deferred_preview: None,
            }],
            false,
        );
        let selection = host.preview_selection().unwrap();
        host.publish_preview(&selection, crate::PreviewStatus::Content(prepared));
        (host.frame().unwrap(), weak, pixels)
    }

    fn assert_current_image_draws(view: &ViewModel) {
        let frame = build_launcher_frame(
            &create_launcher_context(),
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 520.0),
                )),
                ..Default::default()
            },
            view,
        );
        let image = frame
            .output
            .textures_delta
            .set
            .iter()
            .find(|(_, delta)| delta.image.size() == [2, 1])
            .expect("the surviving session must still upload its image");
        let egui::ImageData::Color(pixels) = &image.1.image else {
            panic!("preview pixels must be a color texture");
        };
        assert!(pixels
            .pixels
            .iter()
            .all(|pixel| *pixel == egui::Color32::from_rgb(17, 81, 203)));
    }

    #[test]
    fn hiding_releases_queued_and_consumed_preview_content_including_overlay_ownership() {
        for shutdown in [false, true] {
            for queued in [false, true] {
                let state = SharedState::default();
                let session = state.claim_activation().unwrap();
                let (view, prepared, pixels) = image_frame();
                assert_current_image_draws(&view);
                {
                    let mut mailbox = lock_recover(&state.frames);
                    record_overlay(&mut mailbox, session, &view);
                    if queued {
                        mailbox.latest = Some(PendingFrame { session, model: view });
                    } else {
                        drop(view);
                    }
                }
                // The host frame has moved into the mailbox, or was consumed
                // and dropped; only native retained owners now remain.
                assert!(prepared.upgrade().is_some());
                assert!(state.claim_hide(session));
                if shutdown {
                    state.clear_all_frames();
                } else {
                    state.clear_frames(session);
                }
                assert!(
                    prepared.upgrade().is_none(),
                    "hide must release prepared presentation content"
                );
                assert!(
                    pixels.upgrade().is_none(),
                    "hide must release the producer's CPU image bytes"
                );
            }
        }
    }

    #[test]
    fn stale_hide_preserves_the_new_sessions_image_and_overlay() {
        let state = SharedState::default();
        let first = state.claim_activation().unwrap();
        assert!(state.claim_hide(first));
        let current = state.claim_activation().unwrap();
        let (view, prepared, pixels) = image_frame();
        {
            let mut mailbox = lock_recover(&state.frames);
            record_overlay(&mut mailbox, current, &view);
            mailbox.latest = Some(PendingFrame {
                session: current,
                model: view,
            });
        }
        state.clear_frames(first);
        {
            let mailbox = lock_recover(&state.frames);
            assert_current_image_draws(
                &mailbox
                    .latest
                    .as_ref()
                    .expect("new frame survives stale hide")
                    .model,
            );
            let Some(crate::PreviewStatus::Content(content)) = &mailbox.overlay.preview.status else {
                panic!("new session's overlay image must survive stale hide");
            };
            assert!(std::ptr::eq(Arc::as_ptr(content), prepared.as_ptr()));
            assert_eq!(mailbox.overlay_session, Some(current));
            assert_eq!(
                mailbox.host_generation,
                Some(crikey_core::Generation::from_raw(4))
            );
        }
        assert!(pixels.upgrade().is_some());
        state.clear_frames(current);
        assert!(prepared.upgrade().is_none());
        assert!(pixels.upgrade().is_none());
    }

    #[test]
    fn a_hide_from_an_old_session_cannot_claim_a_new_activation() {
        let state = SharedState::default();
        let first = state.claim_activation().expect("first activation is claimed");
        assert!(state.claim_hide(first));

        let second = state.claim_activation().expect("second activation is claimed");
        assert!(second > first);
        assert!(!state.claim_hide(first));
        assert!(state.is_visible_session(second));
    }

    #[test]
    fn a_failed_old_toggle_cannot_restore_visibility_over_a_new_session() {
        let state = SharedState::default();
        let first = state.claim_activation().expect("first activation is claimed");
        assert!(state.claim_hide(first));

        let second = state.claim_activation().expect("second activation is claimed");
        state.restore_visible(first);

        assert!(state.is_visible_session(second));
    }

    /// A `FrameReady` that finds nothing to draw still spends the wake it
    /// carried. If the wake outlived it, `submit_frame` would keep believing a
    /// wake-up was already on its way and the loop would stop being told about
    /// new frames, while the frame itself must survive so the activation that
    /// is still on its way can pick it up.
    #[test]
    fn acknowledging_a_wake_retires_it_without_dropping_the_frame() {
        let state = SharedState::default();
        {
            let mut mailbox = lock_recover(&state.frames);
            mailbox.latest = Some(PendingFrame {
                session: 7,
                model: ViewModel {
                    view: None,
                    input_receipt: None,
                    generation: crikey_core::Generation::ZERO,
                    query: String::new(),
                    rows: Arc::default(),
                    selected: 0,
                    root_selection_revision: 0,
                    pending_plugins: false,
                    action_panel: None,
                    settings_open: false,
                    settings: Arc::default(),
                    setting_edits: Arc::default(),
                    command_management: Arc::default(),
                    settings_focus: None,
                    page: None,
                    show_hints: true,
                    rounded_corners: true,
                    preview: Default::default(),
                    navigation: Default::default(),
                },
            });
            mailbox.wake_session = Some(7);
        }

        state.acknowledge_wake(6);
        assert_eq!(lock_recover(&state.frames).wake_session, Some(7));

        state.acknowledge_wake(7);
        let mailbox = lock_recover(&state.frames);
        assert_eq!(mailbox.wake_session, None);
        assert!(mailbox.latest.is_some());
    }

    /// The defect: clicking away left the launcher on screen. Losing focus
    /// while a session is on screen and holding the keyboard is the click-away,
    /// and it has to dismiss.
    #[test]
    fn losing_focus_while_shown_dismisses_the_launcher() {
        assert!(should_dismiss_on_focus_change(false, true, true));
    }

    /// Hiding the window makes the compositor send `Focused(false)` after the
    /// session has already been closed. Acting on it would dismiss a second
    /// time, and after a quick re-activation it would close the new session.
    #[test]
    fn the_focus_loss_that_hiding_causes_is_not_a_second_dismissal() {
        assert!(!should_dismiss_on_focus_change(false, false, true));
        assert!(!should_dismiss_on_focus_change(false, true, false));
    }

    /// Xvfb without a window manager never focuses the window, so the launcher
    /// must not read the resulting focus report as the user clicking away.
    #[test]
    fn a_window_that_never_gained_focus_does_not_dismiss_itself() {
        assert!(!should_dismiss_on_focus_change(false, true, false));
    }

    /// Gaining focus is how a session starts, never a reason to end one.
    #[test]
    fn gaining_focus_is_never_a_dismissal() {
        assert!(!should_dismiss_on_focus_change(true, true, false));
        assert!(!should_dismiss_on_focus_change(true, true, true));
    }

    /// One announcement per session until it is consumed.
    ///
    /// A file search answering three times before the loop next runs must buy
    /// one wake, not three: the host drains every driver when it runs, so the
    /// extra events would each turn the loop for nothing.
    #[test]
    fn answer_wakes_coalesce_until_the_loop_consumes_one() {
        let state = SharedState::default();
        let session = state.claim_activation().expect("the session is claimed");

        assert!(state.claim_answer_wake(session), "the first answer is announced");
        assert!(
            !state.claim_answer_wake(session),
            "an answer arriving before the loop ran must not buy a second wake"
        );

        state.acknowledge_answer_wake(session);
        assert!(
            state.claim_answer_wake(session),
            "once the loop has consumed the announcement the next answer must be able to make one"
        );
    }

    #[test]
    fn action_completion_wakes_are_process_scoped_and_coalesce_until_drained() {
        let state = SharedState::default();
        assert!(!state.is_visible());
        assert!(state.claim_action_wake());
        assert!(!state.claim_action_wake());
        let session = state.claim_activation().unwrap();
        assert!(state.is_visible_session(session));
        assert!(
            !state.claim_action_wake(),
            "activation cannot discard a process wake"
        );
        assert!(state.claim_hide(session));
        assert!(!state.is_visible());
        state.acknowledge_action_wake();
        assert!(
            state.claim_action_wake(),
            "hidden terminal work can announce another drain"
        );
        assert!(!state.is_visible());
    }

    /// The promise is per session, so an announcement left outstanding by a
    /// session that ended cannot silence the next one.
    #[test]
    fn an_unconsumed_answer_wake_does_not_silence_the_next_session() {
        let state = SharedState::default();
        let first = state.claim_activation().expect("the first session is claimed");
        assert!(state.claim_answer_wake(first));
        assert!(state.claim_hide(first));

        let second = state.claim_activation().expect("the second session is claimed");
        assert!(
            state.claim_answer_wake(second),
            "a new session starts owing nothing, whatever the last one left behind"
        );
        state.acknowledge_answer_wake(first);
        assert!(
            !state.claim_answer_wake(second),
            "acknowledging the old session's announcement must not retire the live one"
        );
    }
}

#[test]
fn clearing_all_frames_releases_a_queued_frame_for_shutdown() {
    let state = SharedState::default();
    {
        let mut mailbox = lock_recover(&state.frames);
        mailbox.latest = Some(PendingFrame {
            session: 1,
            model: ViewModel {
                view: None,
                input_receipt: None,
                generation: crikey_core::Generation::ZERO,
                query: String::new(),
                rows: Arc::default(),
                selected: 0,
                root_selection_revision: 0,
                pending_plugins: false,
                action_panel: None,
                settings_open: false,
                settings: Arc::default(),
                setting_edits: Arc::default(),
                command_management: Arc::default(),
                settings_focus: None,
                page: None,
                show_hints: true,
                rounded_corners: true,
                preview: Default::default(),
                navigation: Default::default(),
            },
        });
        mailbox.wake_session = Some(1);
    }

    state.clear_all_frames();

    let mailbox = lock_recover(&state.frames);
    assert!(mailbox.latest.is_none());
    assert!(mailbox.wake_session.is_none());
}

#[cfg(test)]
mod settings_hint_tests {
    use super::*;

    fn row(control: SettingControl) -> SettingRow {
        SettingRow {
            key: "launcher.thing".to_owned(),
            label: "Thing".to_owned(),
            value: "value".to_owned(),
            source: "default".to_owned(),
            control,
        }
    }

    /// The legend has to describe the controls on screen. A sheet of switches
    /// told to press Enter is being told to press a key that does nothing, and
    /// a typed edit told that it applies at once is being lied to about
    /// whether it has saved.
    #[test]
    fn the_commit_hint_describes_the_controls_the_sheet_is_showing() {
        let switch = row(SettingControl::Toggle { on: true });
        let editor = row(SettingControl::Text);

        let switches_only = commit_hint(&[switch.clone()]).expect("a sheet of switches says so");
        assert!(!switches_only.contains("Enter"), "got {switches_only:?}");
        assert!(switches_only.contains("Switches"), "got {switches_only:?}");

        let editors_only = commit_hint(&[editor.clone()]).expect("a sheet of editors says so");
        assert!(editors_only.contains("Enter"), "got {editors_only:?}");
        assert!(!editors_only.contains("Switches"), "got {editors_only:?}");

        // The shipped launcher is this case: a hotkey and a ceiling to type,
        // and two switches.
        let both = commit_hint(&[switch, editor]).expect("a mixed sheet says both");
        assert!(both.contains("Enter"), "got {both:?}");
        assert!(both.contains("Switches"), "got {both:?}");
    }

    /// Nothing to commit, nothing to say: the empty-state sentence above the
    /// footer has already explained that the host published no settings.
    #[test]
    fn an_empty_sheet_offers_no_commit_hint() {
        assert_eq!(commit_hint(&[]), None);
    }
}

#[cfg(test)]
mod label_tests {
    use super::*;

    #[test]
    fn an_empty_result_label_gets_a_visible_fallback() {
        let row = ResultRow {
            target: crate::ActionTarget::Result {
                owner: crikey_core::PluginId("label-fixture".into()),
                item: crikey_core::ItemId("untitled".to_owned()),
            },
            source: Some(crate::ResultSource {
                owner: crikey_core::PluginId("label-fixture".into()),
                item: crikey_core::ItemId("untitled".to_owned()),
                kind: crate::ResultSourceKind::Ordinary,
            }),
            command_state: None,
            label: String::new(),
            description: String::new(),
            icon_reference: None,
            icon: None,
            category: String::new(),
            plugin_name: String::new(),
            highlights: Vec::new(),
            argument_hint: None,
            status: None,
            default_action: None,
            alternate_actions: Vec::new(),
            deferred_preview: None,
        };

        assert_eq!(
            highlighted_label(&row, &crate::appearance::ResolvedAppearance::default().palette).text,
            "(unnamed result)"
        );
    }

    #[test]
    fn a_highlight_range_inside_a_utf8_character_is_ignored_safely() {
        let row = ResultRow {
            target: crate::ActionTarget::Result {
                owner: crikey_core::PluginId("label-fixture".into()),
                item: crikey_core::ItemId("cafe".to_owned()),
            },
            source: Some(crate::ResultSource {
                owner: crikey_core::PluginId("label-fixture".into()),
                item: crikey_core::ItemId("cafe".to_owned()),
                kind: crate::ResultSourceKind::Ordinary,
            }),
            command_state: None,
            label: "café".to_owned(),
            description: String::new(),
            icon_reference: None,
            icon: None,
            category: String::new(),
            plugin_name: String::new(),
            highlights: vec![(4, 5)],
            argument_hint: None,
            status: None,
            default_action: None,
            alternate_actions: Vec::new(),
            deferred_preview: None,
        };

        assert_eq!(
            highlighted_label(&row, &crate::appearance::ResolvedAppearance::default().palette).text,
            "café"
        );
    }
}

#[cfg(test)]
mod surface_tests {
    use super::*;

    /// A shaped window needs a blending mode even when the backend advertises
    /// an opaque one first. This is the case `.first()` got right only by luck.
    #[test]
    fn an_opaque_mode_never_wins_over_one_that_blends() {
        let modes = [
            wgpu::CompositeAlphaMode::Opaque,
            wgpu::CompositeAlphaMode::PreMultiplied,
        ];
        assert_eq!(
            preferred_alpha_mode(&modes, true),
            Some(wgpu::CompositeAlphaMode::PreMultiplied)
        );
    }

    /// The reverse, and the reason the desktop is asked at all: where nothing
    /// composites, a blending surface would present the corners black. An
    /// opaque one is what the square fallback is drawn on.
    #[test]
    fn an_uncomposited_desktop_takes_the_opaque_mode() {
        let modes = [
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::Opaque,
        ];
        assert_eq!(
            preferred_alpha_mode(&modes, false),
            Some(wgpu::CompositeAlphaMode::Opaque)
        );
    }

    /// egui emits premultiplied colours, so that mode is preferred over
    /// postmultiplied when a shaped surface offers both.
    #[test]
    fn premultiplied_is_preferred_over_postmultiplied() {
        let modes = [
            wgpu::CompositeAlphaMode::PostMultiplied,
            wgpu::CompositeAlphaMode::PreMultiplied,
        ];
        assert_eq!(
            preferred_alpha_mode(&modes, true),
            Some(wgpu::CompositeAlphaMode::PreMultiplied)
        );
    }

    /// `Auto` resolves against the real surface and is the shared fallback
    /// when neither preference is advertised.
    #[test]
    fn auto_is_the_fallback_for_either_intent() {
        let modes = [wgpu::CompositeAlphaMode::Auto];
        assert_eq!(
            preferred_alpha_mode(&modes, true),
            Some(wgpu::CompositeAlphaMode::Auto)
        );
        assert_eq!(
            preferred_alpha_mode(&modes, false),
            Some(wgpu::CompositeAlphaMode::Auto)
        );
    }

    /// A surface offering neither preference still opens: the window loses its
    /// rounded corners rather than the launcher losing its window, and
    /// `clear_color` is what keeps that honest.
    #[test]
    fn the_first_advertised_mode_is_the_last_resort() {
        let modes = [wgpu::CompositeAlphaMode::PostMultiplied];
        assert_eq!(
            preferred_alpha_mode(&modes, false),
            Some(wgpu::CompositeAlphaMode::PostMultiplied)
        );
    }

    /// An empty capability list stays an error: there is no mode to configure
    /// the surface with.
    #[test]
    fn no_advertised_mode_is_an_error_rather_than_a_guess() {
        assert_eq!(preferred_alpha_mode(&[], true), None);
        assert_eq!(preferred_alpha_mode(&[], false), None);
    }

    /// The exact pair Mesa advertises for an X11 surface, and a mode that must
    /// not be mistaken for a blending one.
    ///
    /// `Inherit` says the alpha behaviour is unknown to Vulkan and settable
    /// only outside it, so a surface offering it has promised nothing.
    /// Selecting it would leave the corners unpainted on the strength of a
    /// guess, and where the guess is wrong they present as black notches. The
    /// opaque surface is the honest choice, and X11 is rounded by clipping the
    /// window rather than by trusting this.
    #[test]
    fn an_unpromised_blend_is_not_mistaken_for_one() {
        let modes = [
            wgpu::CompositeAlphaMode::Opaque,
            wgpu::CompositeAlphaMode::Inherit,
        ];
        assert_eq!(
            preferred_alpha_mode(&modes, true),
            Some(wgpu::CompositeAlphaMode::Opaque),
            "a mode that promises nothing must not be taken for one that blends"
        );
        assert_eq!(
            preferred_alpha_mode(&modes, false),
            Some(wgpu::CompositeAlphaMode::Opaque)
        );
    }

    /// The ways of losing the shape are fixed in different places, so a user
    /// who reports square corners has to be told which one they hit.
    #[test]
    fn a_square_window_says_which_refusal_it_hit() {
        // Windows reaches this only on a release with no corner preference,
        // and is never missing a compositor: telling a Windows user their
        // desktop is not compositing would send them after a setting that
        // platform does not have.
        if cfg!(target_os = "windows") {
            let old = square_corner_reason(false).expect("an unsupported Windows is reported");
            assert!(!old.contains("compositing"), "got {old:?}");
            assert!(old.contains("Windows"), "got {old:?}");
            return;
        }
        let desktop = square_corner_reason(false).expect("a desktop refusal is reported");
        let surface = square_corner_reason(true).expect("a surface refusal is reported");
        assert_ne!(
            desktop, surface,
            "one message for both refusals tells a user nothing they did not already see"
        );
        assert!(desktop.contains("desktop"), "got {desktop:?}");
        assert!(surface.contains("surface"), "got {surface:?}");
    }

    /// A 1440-logical-pixel launcher at 150% scaling configures a 2160-pixel
    /// surface. The downlevel 2048 limit used to make that startup panic even
    /// when the adapter supported the monitor's physical extent.
    #[test]
    fn device_limits_cover_a_high_dpi_surface() {
        let downlevel = wgpu::Limits::downlevel_defaults();
        let adapter = wgpu::Limits {
            max_texture_dimension_2d: 8192,
            ..downlevel.clone()
        };

        let requested = required_device_limits(adapter);

        assert!(requested.max_texture_dimension_2d >= 2160);
        assert_eq!(requested.max_bind_groups, downlevel.max_bind_groups);
    }
}

#[cfg(test)]
mod window_geometry_tests {
    use super::*;

    #[test]
    fn large_show_and_live_transition_plan_contained_settings_requests() {
        let screen = PhysicalSize::new(800, 600);
        let origin = PhysicalPosition::new(0, 0);
        let normal = theme::Metrics::new(
            crate::appearance::InterfaceSize::Default,
            crate::appearance::ResultDensity::Default,
        );
        let large = theme::Metrics::new(
            crate::appearance::InterfaceSize::Large,
            crate::appearance::ResultDensity::Default,
        );
        let mut launcher = crate::LauncherViewModel::new();
        launcher.activate();
        launcher.apply(UiCommand::OpenSettings);
        let settings = launcher.frame().unwrap();
        assert!(settings.settings_open);
        for initial in [&normal, &large] {
            let expanded = physical_window_height(applied_expanded_height(520, initial), 1.0);
            let (x, y) = centred_origin(screen, 720, expanded);
            let shown = PhysicalPosition::new(x as i32, y as i32);
            let request = window_height_request(&settings, PhysicalSize::new(720, 96), 520, &large, 1.0);
            assert_eq!(request, PhysicalSize::new(720, 598));
            let position = contained_window_position(shown, request, origin, screen);
            assert_eq!(position.x, 40);
            assert!(position.y >= 0);
            assert!(position.y as u32 + request.height <= screen.height);
            if initial.scale == large.scale {
                assert_eq!(shown.y, 1, "show reserves the applied expanded height");
                assert_eq!(position, shown);
            } else {
                assert_eq!(shown.y, 40);
                assert_eq!(position.y, 2, "live growth preserves a reachable lower edge");
            }
        }
    }

    /// A backend that resizes asynchronously -- X11, Wayland, and Windows in
    /// several situations -- answers `request_inner_size` with `None`. The
    /// frame built in that gap must already be the height the window is
    /// becoming: an old-size image presented into a new-size window is scaled
    /// up by the compositor, which is the single-frame stretch of the query
    /// field the owner reported when results arrive.
    #[test]
    fn an_asynchronous_resize_builds_the_frame_at_the_requested_height() {
        let current = PhysicalSize::new(720, 96);

        assert_eq!(next_frame_size(current, 420, None), PhysicalSize::new(720, 420));
    }

    /// Shrinking is the same artefact with the stretch running the other way:
    /// a tall image squeezed into a short window. Clearing the results back to
    /// the compact box goes through the identical path, so it gets the
    /// identical answer.
    #[test]
    fn an_asynchronous_shrink_builds_the_frame_at_the_requested_height() {
        let current = PhysicalSize::new(720, 420);

        assert_eq!(next_frame_size(current, 96, None), PhysicalSize::new(720, 96));
    }

    /// A backend that resizes synchronously answers with the size it actually
    /// gave, which is not always the size that was asked for -- a minimum size
    /// or a tiling constraint can cut it down. The granted size is what the
    /// window really is, so it wins over the request.
    #[test]
    fn a_granted_resize_wins_over_the_requested_height() {
        let current = PhysicalSize::new(720, 96);

        assert_eq!(
            next_frame_size(current, 420, Some(PhysicalSize::new(720, 300))),
            PhysicalSize::new(720, 300)
        );
    }

    /// The height the window already has asks for no resize at all, so the
    /// frame is built at the size it is: this is the case that must stay a
    /// cheap no-op through `resize`'s unchanged-size early return, every frame
    /// the launcher draws without the result count changing.
    #[test]
    fn a_height_that_is_already_current_leaves_the_frame_size_alone() {
        let current = PhysicalSize::new(720, 96);

        assert_eq!(next_frame_size(current, 96, None), current);
    }

    /// The window is centred horizontally, but vertically the origin comes from
    /// the expanded height, so that the window is centred once it is showing
    /// results rather than while it is still an empty box. Centring the compact
    /// height here instead would put the origin at 1934, which is the bug this
    /// pins.
    #[test]
    fn the_vertical_origin_leaves_room_for_the_expanded_window_below_it() {
        let screen = PhysicalSize::new(2560, 4000);
        let expanded = 1000;

        let (x, y) = centred_origin(screen, 720, expanded);

        assert_eq!(x, (2560 - 720) / 2);
        assert_eq!(y, (4000 - 1000) / 2);
        // The expanded window ends as far above the bottom edge as it starts
        // below the top one, which is what "centred upon expansion" means.
        assert_eq!(y, screen.height - (y + expanded));
    }

    /// A window wider or taller than the monitor must land at the edge. These
    /// are unsigned pixel counts, so an unguarded subtraction would wrap to
    /// roughly four billion and throw the window off the desktop entirely.
    #[test]
    fn a_window_larger_than_the_monitor_lands_at_the_origin_rather_than_wrapping() {
        let screen = PhysicalSize::new(800, 600);

        assert_eq!(centred_origin(screen, 1920, 1080), (0, 0));
        // Each axis saturates on its own: a narrow window on a short screen
        // still gets its horizontal centring.
        assert_eq!(centred_origin(screen, 400, 1080), (200, 0));
        assert_eq!(centred_origin(screen, 1920, 400), (0, 100));
    }

    fn view(query: &str, settings_open: bool) -> ViewModel {
        ViewModel {
            view: None,
            input_receipt: None,
            generation: crikey_core::Generation::ZERO,
            query: query.to_owned(),
            rows: Arc::default(),
            selected: 0,
            root_selection_revision: 0,
            pending_plugins: false,
            action_panel: None,
            settings_open,
            settings: Arc::default(),
            setting_edits: Arc::default(),
            command_management: Arc::default(),
            settings_focus: None,
            page: None,
            show_hints: true,
            rounded_corners: true,
            preview: Default::default(),
            navigation: Default::default(),
        }
    }

    /// A model showing `count` results, each with every optional field a row
    /// can draw: the tallest a row gets is what the row metrics must cover.
    fn view_with_rows(count: usize) -> ViewModel {
        let rows: Vec<ResultRow> = (0..count)
            .map(|index| ResultRow {
                target: crate::ActionTarget::Result {
                    owner: crikey_core::PluginId("geometry-fixture".into()),
                    item: crikey_core::ItemId(format!("item-{index}")),
                },
                source: Some(crate::ResultSource {
                    owner: crikey_core::PluginId("geometry-fixture".into()),
                    item: crikey_core::ItemId(format!("item-{index}")),
                    kind: crate::ResultSourceKind::Ordinary,
                }),
                command_state: None,
                label: format!("Result {index}"),
                description: "A description that occupies the second line".to_owned(),
                icon_reference: None,
                icon: None,
                category: "Application".to_owned(),
                plugin_name: "builtin".to_owned(),
                highlights: Vec::new(),
                argument_hint: None,
                status: None,
                default_action: None,
                alternate_actions: Vec::new(),
                deferred_preview: None,
            })
            .collect();
        ViewModel {
            query: "q".to_owned(),
            rows: rows.into(),
            ..view("q", false)
        }
    }

    /// A provider driver publishes from its own thread and can only describe
    /// results. If its frame were taken at face value the first suggestion to
    /// arrive would close a settings panel the user is typing into.
    #[test]
    fn a_provider_frame_inherits_the_settings_surface_the_host_last_published() {
        let mut mailbox = FrameMailbox::default();
        let mut host = view("", true);
        host.root_selection_revision = 7;
        host.settings = vec![SettingRow {
            key: "launcher.activation-hotkey".to_owned(),
            label: "Activation hotkey".to_owned(),
            value: "Ctrl+Alt+Space".to_owned(),
            source: "default".to_owned(),
            control: SettingControl::Text,
        }]
        .into();
        host.settings_focus = Some("launcher.activation-hotkey".to_owned());
        record_overlay(&mut mailbox, 7, &host);

        let published = with_overlay(&mailbox, 7, &view("term", false));
        assert_eq!(
            published.root_selection_revision, 7,
            "provider defaults cannot replace host follow intent"
        );
        assert_eq!(
            with_overlay(&mailbox, 8, &view("term", false)).root_selection_revision,
            0,
            "follow intent cannot cross activation sessions"
        );
        assert!(
            published.settings_open,
            "a provider must not close the surface the user is editing"
        );
        assert_eq!(published.settings.len(), 1, "the rows survive the provider frame");
        assert_eq!(
            published.settings_focus.as_deref(),
            Some("launcher.activation-hotkey")
        );
        assert_eq!(
            published.query, "term",
            "the provider still owns the results half"
        );

        record_overlay(&mut mailbox, 7, &view("term", false));
        assert!(
            !with_overlay(&mailbox, 7, &view("term", false)).settings_open,
            "closing the surface is the host's to say, and it sticks"
        );
    }

    #[test]
    fn native_scope_keys_keep_exact_modifiers_and_compiled_navigation_precedence() {
        use crate::navigation::{CompiledNavigation, NavigationStyle};
        fn apply(
            state: &mut crate::LauncherViewModel,
            command: UiCommand,
            scopes: &mut Vec<Option<crate::ScopeIdentity>>,
            effects: &mut Vec<crate::UiEffect>,
        ) {
            if let UiCommand::SetScope(scope) = &command {
                scopes.push(scope.clone());
            }
            match state.apply(command) {
                Some(crate::UiEffect::InputBatch {
                    continuation,
                    commands,
                }) => {
                    for command in commands {
                        apply(state, command, scopes, effects);
                    }
                    if let Some(token) = continuation {
                        state.finish_input_batch(token);
                    }
                }
                Some(effect) => effects.push(effect),
                None => {}
            }
        }
        let input = |events| RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 640.0))),
            focused: true,
            events,
            ..Default::default()
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        for mode in ["modified", "override", "default"] {
            let context = create_launcher_context();
            if mode == "override" {
                set_launcher_navigation(
                    &context,
                    Arc::new(
                        CompiledNavigation::compile(NavigationStyle::Default, r#"{"next":["Alt+Down"]}"#)
                            .unwrap(),
                    ),
                );
            }
            let generation = crikey_core::Generation::from_raw(1);
            let choice = crate::ScopeChoice {
                identity: crate::ScopeIdentity {
                    owner: crikey_core::PluginId("scope.native".into()),
                    id: crikey_core::result_presentation::ScopeId("exact".into()),
                    source: crate::PublicationIdentity::Suggestion {
                        generation,
                        producer: 1,
                    },
                },
                label: "Native scope".into(),
            };
            let mut state = crate::LauncherViewModel::new();
            state.activate();
            state.apply(UiCommand::SetQuery("q".into()));
            state.begin_generation(generation);
            state.publish(generation, view_with_rows(2).rows.to_vec(), false);
            state.set_root_presentation(generation, vec![choice.clone()], Vec::new(), Vec::new());
            let mut view = state.frame().unwrap();
            let initial = build_launcher_frame(&context, input(vec![]), &view);
            let mut effects = Vec::new();
            let mut scopes = Vec::new();
            for command in initial.commands {
                apply(&mut state, command, &mut scopes, &mut effects);
            }
            if let Some(current) = state.frame() {
                view = current;
            }
            assert_eq!(context.memory(|memory| memory.focused()), Some(query_edit_id()));
            let mut events = Vec::new();
            if mode != "override" {
                events.push(egui::Event::Text("x".into()));
            }
            let start = events.len();
            // The off-macOS bridge reports ALT for both delivered chords.
            events.push(key(egui::Key::ArrowDown, egui::Modifiers::ALT));
            let mut native = NativeNavigationInput::default();
            native.record(
                &events,
                start,
                if mode == "modified" {
                    ModifiersState::ALT | ModifiersState::SUPER
                } else {
                    ModifiersState::ALT
                },
            );
            if mode == "default" {
                let start = events.len();
                events.push(key(egui::Key::ArrowDown, egui::Modifiers::NONE));
                events.push(key(egui::Key::Enter, egui::Modifiers::NONE));
                native.record(&events, start, ModifiersState::empty());
            }
            context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
            let frame = build_launcher_frame(&context, input(events), &view);
            for command in frame.commands {
                apply(&mut state, command, &mut scopes, &mut effects);
            }
            assert!(effects
                .iter()
                .all(|effect| matches!(effect, crate::UiEffect::Query(_))));
            if let Some(current) = state.frame() {
                view = current;
            }
            assert!(!context.memory(|memory| memory.any_popup_open()));
            match mode {
                "modified" => {
                    assert!(scopes.is_empty(), "Alt+Meta+Down must not open or commit scope");
                    assert_eq!(view.query, "qx");
                    assert!(state.selected_scope().is_none());
                }
                "override" => {
                    assert!(scopes.is_empty(), "compiled navigation owns Alt+Down");
                    assert_eq!(view.selected, 1);
                    assert!(state.selected_scope().is_none());
                }
                _ => {
                    assert_eq!(scopes, vec![Some(choice.identity.clone())]);
                    assert_eq!(state.selected_scope(), Some(&choice.identity));
                    assert_eq!(view.query, "qx", "the real query editor owns the prefix");
                    assert!(!state.admits_root_generation(generation));
                }
            }
        }
    }

    // On macOS Meta+Enter is the editor's legitimate COMMAND submission.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn native_typed_prepass_does_not_submit_lossy_meta_enter_after_moved_text() {
        use crikey_core::structured_arguments::{
            ArgumentField, ArgumentSchema, ExecutableKey, FieldId, FieldKind, OwnedItem, StructuredValue,
        };
        let context = create_launcher_context();
        let generation = crikey_core::Generation::from_raw(1);
        let row = view_with_rows(1).rows[0].clone();
        let crate::ActionTarget::Result { owner, item } = &row.target else {
            unreachable!()
        };
        let executable = ExecutableKey {
            target: OwnedItem {
                owner: owner.clone(),
                item: item.clone(),
            },
            action: None,
        };
        let schema = Arc::new(ArgumentSchema {
            fields: vec![ArgumentField {
                id: FieldId("value".into()),
                label: "Value".into(),
                required: true,
                placeholder: None,
                validation_message: None,
                kind: FieldKind::Text {
                    min_bytes: 1,
                    max_bytes: 64,
                    multiline: false,
                    default: None,
                },
            }],
        });
        let mut state = crate::LauncherViewModel::new();
        state.activate();
        state.apply(UiCommand::SetQuery("q".into()));
        state.begin_generation(generation);
        state.publish(generation, vec![row], false);
        assert!(state.open_inline_arguments(
            1,
            executable,
            schema,
            crate::PublicationIdentity::Suggestion {
                generation,
                producer: 1
            },
            None,
        ));
        let input = |events| RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 640.0))),
            focused: true,
            events,
            ..Default::default()
        };
        let mut editor = crate::typed_input::TypedEditor::default();
        let mut submissions = Vec::new();
        let mut view = state.frame().unwrap();
        let initial = build_launcher_frame_with_transparency(
            &context,
            input(vec![]),
            &view,
            false,
            false,
            &mut editor,
            &mut submissions,
        );
        for command in initial.commands {
            assert!(state.apply(command).is_none());
        }
        if let Some(current) = state.frame() {
            view = current;
        }
        let events = vec![
            egui::Event::Text("prefix".into()),
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let mut native = NativeNavigationInput::default();
        native.record(&events, 1, ModifiersState::SUPER);
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        let frame = build_launcher_frame_with_transparency(
            &context,
            input(events),
            &view,
            false,
            false,
            &mut editor,
            &mut submissions,
        );
        assert!(
            submissions.is_empty(),
            "Super must not become plain Enter submission"
        );
        for command in frame.commands {
            assert!(state.apply(command).is_none());
        }
        if let Some(current) = state.frame() {
            view = current;
        }
        let value = view
            .navigation
            .inline_arguments
            .as_ref()
            .unwrap()
            .draft
            .values
            .get(&FieldId("value".into()));
        assert!(
            matches!(value, Some(crikey_core::structured_arguments::NonSecretValue::Text(text)) if text == "prefix")
        );
        // A lossy Enter may relinquish TextEdit focus. Click the actual
        // rendered value before the distinct, plain submission.
        let position = frame
            .output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "prefix" => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("the real field paints its retained prefix");
        let events = vec![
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
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let mut native = NativeNavigationInput::default();
        native.record(&events, 3, ModifiersState::empty());
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        let frame = build_launcher_frame_with_transparency(
            &context,
            input(events),
            &view,
            false,
            false,
            &mut editor,
            &mut submissions,
        );
        for command in frame.commands {
            assert!(state.apply(command).is_none());
        }
        assert_eq!(submissions.len(), 1);
        assert!(matches!(submissions[0].values.0.get(&FieldId("value".into())),
            Some(StructuredValue::NonSecret(crikey_core::structured_arguments::NonSecretValue::Text(text))) if text == "prefix"));
        build_launcher_frame_with_transparency(
            &context,
            input(vec![]),
            &view,
            false,
            false,
            &mut editor,
            &mut submissions,
        );
        assert_eq!(submissions.len(), 1, "repaint cannot replay typed submission");
    }

    #[test]
    fn native_super_cancel_survives_actions_host_batches_without_execution() {
        use crate::navigation::{CompiledNavigation, NavigationStyle};

        fn apply(
            launcher: &mut crate::LauncherViewModel,
            command: UiCommand,
            effects: &mut Vec<crate::UiEffect>,
        ) {
            match launcher.apply(command) {
                Some(crate::UiEffect::InputBatch {
                    continuation,
                    commands,
                }) => {
                    for command in commands {
                        apply(launcher, command, effects);
                    }
                    if let Some(token) = continuation {
                        launcher.finish_input_batch(token);
                    }
                }
                Some(effect) => effects.push(effect),
                None => {}
            }
        }
        let input = |events| RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 640.0))),
            focused: true,
            events,
            ..Default::default()
        };
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            // Faithful Linux/Windows egui-winit 0.29.1 output: Super
            // affects neither mac_cmd nor command, and Enter emits no Text.
            modifiers: egui::Modifiers::NONE,
        };
        for (activate, name) in [(egui::Key::Enter, "Enter"), (egui::Key::F8, "F8")] {
            for prefix in [false, true] {
                let context = create_launcher_context();
                set_launcher_navigation(
                    &context,
                    Arc::new(
                        CompiledNavigation::compile(
                            NavigationStyle::Default,
                            &format!(r#"{{"activate":["{name}"],"cancel":["Meta+{name}"]}}"#),
                        )
                        .unwrap(),
                    ),
                );
                let mut row = view_with_rows(1).rows[0].clone();
                row.default_action = Some(crikey_core::Action {
                    action_id: crikey_core::ActionId("run".into()),
                    label: "Run".into(),
                    description: String::new(),
                    applicable_categories: Vec::new(),
                    icon_reference: None,
                    execution_policy: crikey_core::ExecutionPolicy::Plugin,
                });
                let target = row.target.clone();
                let mut launcher = crate::LauncherViewModel::new();
                launcher.activate();
                launcher.apply(UiCommand::SetQuery("q".into()));
                launcher.begin_generation(crikey_core::Generation::from_raw(1));
                launcher.publish(crikey_core::Generation::from_raw(1), vec![row], false);
                launcher.apply(UiCommand::ShowActions);
                let mut view = launcher.frame().unwrap();
                build_launcher_frame(&context, input(vec![]), &view);
                assert_eq!(
                    context.memory(|memory| memory.focused()),
                    Some(action_search_id())
                );

                let mut events = Vec::new();
                let mut native = NativeNavigationInput::default();
                if prefix {
                    events.push(key(egui::Key::ArrowDown));
                    native.record(&events, 0, ModifiersState::empty());
                }
                let cancel_index = events.len();
                events.push(key(activate));
                // This is the same adapter recording operation used immediately
                // after on_window_event, before another ModifiersChanged arrives.
                native.record(&events, cancel_index, ModifiersState::SUPER);
                let activation_index = events.len();
                events.push(key(activate));
                native.record(&events, activation_index, ModifiersState::empty());
                context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
                let mut effects = Vec::new();
                let frame = build_launcher_frame(&context, input(events), &view);
                for command in frame.commands {
                    apply(&mut launcher, command, &mut effects);
                }
                assert!(
                    effects.is_empty(),
                    "Cancel must never execute: {name}, prefix={prefix}"
                );
                if prefix {
                    view = launcher.frame().unwrap();
                    assert!(view.action_panel.is_some());
                    let frame = build_launcher_frame(&context, input(vec![]), &view);
                    for command in frame.commands {
                        apply(&mut launcher, command, &mut effects);
                    }
                }
                assert!(effects.is_empty(), "deferred Cancel must never execute");
                view = launcher.frame().unwrap();
                assert!(view.action_panel.is_none());
                let frame = build_launcher_frame(&context, input(vec![]), &view);
                for command in frame.commands {
                    apply(&mut launcher, command, &mut effects);
                }
                assert_eq!(effects.len(), 1, "the later plain key executes exactly once");
                assert!(matches!(
                    (&effects[0], &target),
                    (crate::UiEffect::Execute { owner, item, action }, crate::ActionTarget::Result { owner: expected_owner, item: expected_item })
                        if owner == expected_owner && item == expected_item && action.0 == "run"
                ));
                // frame() emits only dirty projections. Repaint the retained
                // host view even if executing did not publish another frame.
                if let Some(current) = launcher.frame() {
                    view = current;
                }
                let frame = build_launcher_frame(&context, input(vec![]), &view);
                for command in frame.commands {
                    apply(&mut launcher, command, &mut effects);
                }
                assert_eq!(effects.len(), 1, "repaint cannot replay activation");
            }
        }
    }

    #[test]
    fn native_actions_retire_only_adapter_paired_text_and_preserve_emacs_paging() {
        use crate::navigation::{CompiledNavigation, NavigationStyle};
        fn apply(
            launcher: &mut crate::LauncherViewModel,
            command: UiCommand,
            effects: &mut Vec<crate::UiEffect>,
        ) {
            match launcher.apply(command) {
                Some(crate::UiEffect::InputBatch {
                    continuation,
                    commands,
                }) => {
                    for command in commands {
                        apply(launcher, command, effects);
                    }
                    if let Some(token) = continuation {
                        launcher.finish_input_batch(token);
                    }
                }
                Some(effect) => effects.push(effect),
                None => {}
            }
        }
        let input = |events| RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 640.0))),
            focused: true,
            events,
            ..Default::default()
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        for cancel in [true, false] {
            for prefix in [false, true] {
                let context = create_launcher_context();
                set_launcher_navigation(
                    &context,
                    Arc::new(
                        CompiledNavigation::compile(NavigationStyle::Emacs, r#"{"cancel":["Meta+J"]}"#)
                            .unwrap(),
                    ),
                );
                let mut row = view_with_rows(1).rows[0].clone();
                let action = |index| crikey_core::Action {
                    action_id: crikey_core::ActionId(format!("run-{index}")),
                    label: format!("Run {index}"),
                    description: String::new(),
                    applicable_categories: Vec::new(),
                    icon_reference: None,
                    execution_policy: crikey_core::ExecutionPolicy::Plugin,
                };
                row.default_action = Some(action(0));
                row.alternate_actions = (1..20).map(action).collect();
                let mut launcher = crate::LauncherViewModel::new();
                launcher.activate();
                launcher.apply(UiCommand::SetQuery("q".into()));
                launcher.begin_generation(crikey_core::Generation::from_raw(1));
                launcher.publish(crikey_core::Generation::from_raw(1), vec![row], false);
                launcher.apply(UiCommand::ShowActions);
                let view = launcher.frame().unwrap();
                build_launcher_frame(&context, input(vec![]), &view);
                let mut events = Vec::new();
                let mut native = NativeNavigationInput::default();
                if prefix {
                    events.push(key(egui::Key::ArrowDown, egui::Modifiers::NONE));
                    native.record(&events, 0, ModifiersState::empty());
                }
                let start = events.len();
                if cancel {
                    // Off macOS, egui-winit emits both Key(j, NONE) and
                    // Text(j) for a delivered Super+J.
                    events.push(key(egui::Key::J, egui::Modifiers::NONE));
                    events.push(egui::Event::Text("j".into()));
                    native.record(&events, start, ModifiersState::SUPER);
                } else {
                    // Native logical n / KeyEvent.text="n" is printable, but
                    // pinned egui-winit suppresses Text because Ctrl is down.
                    events.push(key(
                        egui::Key::N,
                        egui::Modifiers {
                            ctrl: true,
                            alt: true,
                            command: true,
                            ..Default::default()
                        },
                    ));
                    native.record(&events, start, ModifiersState::CONTROL | ModifiersState::ALT);
                }
                // A distinct native text delivery must not become the preceding
                // key's pair even though it is adjacent after Ctrl+Alt+N.
                events.push(egui::Event::Text("z".into()));
                context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
                let mut effects = Vec::new();
                let frame = build_launcher_frame(&context, input(events), &view);
                for command in frame.commands {
                    apply(&mut launcher, command, &mut effects);
                }
                if prefix {
                    assert!(effects.is_empty());
                    let frame = build_launcher_frame(&context, input(vec![]), &launcher.frame().unwrap());
                    for command in frame.commands {
                        apply(&mut launcher, command, &mut effects);
                    }
                }
                assert!(effects.is_empty(), "neither Cancel nor PageDown executes");
                let view = launcher.frame().unwrap();
                if cancel {
                    assert!(view.action_panel.is_none());
                    assert_eq!(view.query, "q", "paired j must not reach root");
                } else {
                    let panel = view.action_panel.as_ref().unwrap();
                    assert_ne!(
                        panel.selected(),
                        Some(&crate::ActionIdentity::Plugin(crikey_core::ActionId(
                            if prefix { "run-1" } else { "run-0" }.into()
                        ))),
                        "built-in Emacs Ctrl+Alt+N must page the actual panel"
                    );
                    assert_eq!(panel.query(), "");
                }
                let frame = build_launcher_frame(&context, input(vec![]), &view);
                for command in frame.commands {
                    apply(&mut launcher, command, &mut effects);
                }
                let view = launcher.frame().unwrap();
                if cancel {
                    assert_eq!(view.query, "qz", "only distinct typing reaches root");
                    assert!(effects
                        .iter()
                        .all(|effect| matches!(effect, crate::UiEffect::Query(_))));
                } else {
                    assert_eq!(view.action_panel.as_ref().unwrap().query(), "z");
                    assert!(effects.is_empty());
                }
            }
        }
    }

    #[test]
    fn native_actions_preserve_paired_altgr_text_instead_of_emacs_navigation() {
        use crate::navigation::{CompiledNavigation, NavigationStyle};
        let context = create_launcher_context();
        set_launcher_navigation(
            &context,
            Arc::new(CompiledNavigation::compile(NavigationStyle::Emacs, "{}").unwrap()),
        );
        let mut row = view_with_rows(1).rows[0].clone();
        row.default_action = Some(crikey_core::Action {
            action_id: crikey_core::ActionId("run".into()),
            label: "Run".into(),
            description: String::new(),
            applicable_categories: Vec::new(),
            icon_reference: None,
            execution_policy: crikey_core::ExecutionPolicy::Plugin,
        });
        let mut launcher = crate::LauncherViewModel::new();
        launcher.activate();
        launcher.apply(UiCommand::SetQuery("q".into()));
        launcher.begin_generation(crikey_core::Generation::from_raw(1));
        launcher.publish(crikey_core::Generation::from_raw(1), vec![row], false);
        launcher.apply(UiCommand::ShowActions);
        let input = |events| RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 640.0))),
            focused: true,
            events,
            ..Default::default()
        };
        let view = launcher.frame().unwrap();
        build_launcher_frame(&context, input(vec![]), &view);
        // Exercise the existing paired-text AltGr contract through the actual
        // renderer, not just the chord resolver. Physical layout delivery is
        // platform-dependent; no suppressed Text is invented by production.
        let events = vec![
            egui::Event::Key {
                key: egui::Key::N,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    ctrl: true,
                    alt: true,
                    ..Default::default()
                },
            },
            egui::Event::Text("ñ".into()),
        ];
        let mut native = NativeNavigationInput::default();
        native.record(&events, 0, ModifiersState::CONTROL | ModifiersState::ALT);
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        let frame = build_launcher_frame(&context, input(events), &view);
        assert!(!frame.commands.iter().any(|command| matches!(
            command,
            UiCommand::PageDown | UiCommand::ApplyInputBatch { .. } | UiCommand::ActivateSelectedAction
        )));
        for command in frame.commands {
            assert!(launcher.apply(command).is_none());
        }
        assert_eq!(
            launcher.frame().unwrap().action_panel.as_ref().unwrap().query(),
            "ñ"
        );
    }

    #[test]
    fn native_nontext_shortcut_does_not_borrow_later_text_as_altgr() {
        use crate::navigation::{CompiledNavigation, NavigationStyle};
        let context = create_launcher_context();
        set_launcher_navigation(
            &context,
            Arc::new(
                CompiledNavigation::compile(NavigationStyle::Default, r#"{"cancel":["Ctrl+Alt+F8"]}"#)
                    .unwrap(),
            ),
        );
        let mut row = view_with_rows(1).rows[0].clone();
        row.default_action = Some(crikey_core::Action {
            action_id: crikey_core::ActionId("run".into()),
            label: "Run".into(),
            description: String::new(),
            applicable_categories: Vec::new(),
            icon_reference: None,
            execution_policy: crikey_core::ExecutionPolicy::Plugin,
        });
        let mut launcher = crate::LauncherViewModel::new();
        launcher.activate();
        launcher.apply(UiCommand::SetQuery("q".into()));
        launcher.begin_generation(crikey_core::Generation::from_raw(1));
        launcher.publish(crikey_core::Generation::from_raw(1), vec![row], false);
        launcher.apply(UiCommand::ShowActions);
        let input = |events| RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 640.0))),
            focused: true,
            events,
            ..Default::default()
        };
        let view = launcher.frame().unwrap();
        build_launcher_frame(&context, input(vec![]), &view);
        let events = vec![
            egui::Event::Key {
                key: egui::Key::F8,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    ctrl: true,
                    alt: true,
                    command: true,
                    ..Default::default()
                },
            },
            // A later IME/plain-text delivery, not F8's native KeyEvent.text.
            egui::Event::Text("z".into()),
        ];
        let mut native = NativeNavigationInput::default();
        native.record(&events[..1], 0, ModifiersState::CONTROL | ModifiersState::ALT);
        context.data_mut(|data| data.insert_temp(native_navigation_input_id(), native));
        let frame = build_launcher_frame(&context, input(events), &view);
        let [UiCommand::ApplyInputBatch {
            continuation: Some(_),
            commands,
            ..
        }] = frame.commands.as_slice()
        else {
            panic!(
                "native shortcut must be the ordered boundary: {:?}",
                frame.commands
            );
        };
        assert_eq!(
            commands
                .iter()
                .filter(|command| matches!(command, UiCommand::ActionBack))
                .count(),
            1,
            "the batch must cancel exactly once"
        );
        assert!(
            commands.iter().all(|command| matches!(
                command,
                UiCommand::ActionBack | UiCommand::SetLogicalScroll { .. }
            )),
            "only layout scroll reporting may accompany Cancel: {commands:?}"
        );
        for command in frame.commands {
            let Some(crate::UiEffect::InputBatch {
                continuation,
                commands,
            }) = launcher.apply(command)
            else {
                panic!("host must admit the actual Actions batch");
            };
            for command in commands {
                assert!(launcher.apply(command).is_none());
            }
            launcher.finish_input_batch(continuation.unwrap());
        }
        let view = launcher.frame().unwrap();
        assert!(view.action_panel.is_none());
        let frame = build_launcher_frame(&context, input(vec![]), &view);
        for command in frame.commands {
            if let Some(effect) = launcher.apply(command) {
                let crate::UiEffect::InputBatch {
                    continuation,
                    commands,
                } = effect
                else {
                    panic!("continuation must use the real host batch");
                };
                for command in commands {
                    assert!(matches!(
                        launcher.apply(command),
                        None | Some(crate::UiEffect::Query(_))
                    ));
                }
                if let Some(token) = continuation {
                    launcher.finish_input_batch(token);
                }
            }
        }
        assert_eq!(launcher.frame().unwrap().query, "qz");
    }

    #[test]
    fn direct_provider_republication_preserves_or_invalidates_the_owned_input_continuation() {
        fn apply(
            launcher: &mut crate::LauncherViewModel,
            command: UiCommand,
            effects: &mut Vec<crate::UiEffect>,
        ) {
            match launcher.apply(command) {
                Some(crate::UiEffect::InputBatch {
                    continuation,
                    commands,
                }) => {
                    for command in commands {
                        apply(launcher, command, effects);
                    }
                    if let Some(token) = continuation {
                        launcher.finish_input_batch(token);
                    }
                }
                Some(effect) => effects.push(effect),
                None => {}
            }
        }
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let input = |events| RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(720.0, 640.0),
            )),
            focused: true,
            events,
            ..Default::default()
        };
        for mutation in ["unchanged", "target", "action"] {
            let context = create_launcher_context();
            let mut row = view_with_rows(1).rows[0].clone();
            let action = |id: &str, label: &str| crikey_core::Action {
                action_id: crikey_core::ActionId(id.into()),
                label: label.into(),
                description: String::new(),
                applicable_categories: Vec::new(),
                icon_reference: None,
                execution_policy: crikey_core::ExecutionPolicy::Plugin,
            };
            row.default_action = Some(action("run", "Run"));
            row.alternate_actions = vec![action("copy", "Copy A"), action("reveal", "Copy B")];
            let mut launcher = crate::LauncherViewModel::new();
            launcher.activate();
            launcher.apply(UiCommand::SetQuery("q".into()));
            launcher.begin_generation(crikey_core::Generation::from_raw(1));
            launcher.publish(crikey_core::Generation::from_raw(1), vec![row], false);
            launcher.apply(UiCommand::ShowActions);
            let host = launcher.frame().unwrap();
            let _ = build_launcher_frame(&context, input(vec![]), &host);
            let frame = build_launcher_frame(
                &context,
                input(vec![
                    egui::Event::Text("Copy".into()),
                    key(egui::Key::ArrowDown),
                    key(egui::Key::Enter),
                ]),
                &host,
            );
            let mut effects = Vec::new();
            for command in frame.commands {
                apply(&mut launcher, command, &mut effects);
            }
            assert!(effects.is_empty());
            let host = launcher.frame().unwrap();
            let mut provider = host.clone();
            provider.view = None;
            provider.input_receipt = None;
            provider.action_panel = None;
            if mutation != "unchanged" {
                let mut row = provider.rows[0].clone();
                if mutation == "target" {
                    let source = row.source.as_mut().unwrap();
                    source.item = crikey_core::ItemId("replacement".into());
                    row.target = crate::ActionTarget::Result {
                        owner: source.owner.clone(),
                        item: source.item.clone(),
                    };
                } else {
                    row.alternate_actions
                        .retain(|action| action.action_id.0 != "reveal");
                }
                provider.rows = vec![row].into();
            }
            // This is the results-only mailbox path used by submit_results;
            // provider defaults must not replace host editor ownership.
            let mut mailbox = FrameMailbox::default();
            assert!(mailbox.publish(7, &host, FrameSource::Host));
            assert!(mailbox.publish(7, &provider, FrameSource::Provider));
            if mutation != "unchanged" {
                let mut restored = host.clone();
                restored.view = None;
                restored.input_receipt = None;
                restored.action_panel = None;
                assert!(mailbox.publish(7, &restored, FrameSource::Provider));
                assert!(mailbox
                    .latest
                    .as_ref()
                    .unwrap()
                    .model
                    .action_panel
                    .as_ref()
                    .unwrap()
                    .invalidation()
                    .is_some());
                // A cosmetic host republication with the same panel token
                // cannot undo an earlier admitted provider retirement either.
                assert!(mailbox.publish(7, &host, FrameSource::Host));
                assert!(mailbox
                    .latest
                    .as_ref()
                    .unwrap()
                    .model
                    .action_panel
                    .as_ref()
                    .unwrap()
                    .invalidation()
                    .is_some());
            }
            let overlaid = mailbox.latest.as_ref().unwrap().model.clone();
            assert_eq!(overlaid.view, host.view);
            assert!(Arc::ptr_eq(
                overlaid.input_receipt.as_ref().unwrap(),
                host.input_receipt.as_ref().unwrap(),
            ));
            let frame = build_launcher_frame(&context, input(vec![]), &overlaid);
            for command in frame.commands {
                apply(&mut launcher, command, &mut effects);
            }
            if mutation == "unchanged" {
                assert_eq!(
                    effects,
                    vec![crate::UiEffect::Execute {
                        owner: crikey_core::PluginId("geometry-fixture".into()),
                        item: crikey_core::ItemId("item-0".into()),
                        action: crikey_core::ActionId("reveal".into()),
                    }]
                );
            } else {
                assert!(effects.is_empty(), "{mutation}");
                let old_token = host.action_panel.as_ref().unwrap().focus_token();
                launcher.apply(UiCommand::ActionBack);
                launcher.apply(UiCommand::ActionBack);
                launcher.apply(UiCommand::ShowActions);
                let reopened = launcher.frame().unwrap();
                assert_ne!(reopened.action_panel.as_ref().unwrap().focus_token(), old_token);
                assert!(mailbox.publish(7, &reopened, FrameSource::Host));
                assert!(mailbox
                    .latest
                    .as_ref()
                    .unwrap()
                    .model
                    .action_panel
                    .as_ref()
                    .unwrap()
                    .invalidation()
                    .is_none());
                let _ = build_launcher_frame(&context, input(vec![]), &reopened);
                let frame = build_launcher_frame(&context, input(vec![key(egui::Key::Enter)]), &reopened);
                for command in frame.commands {
                    apply(&mut launcher, command, &mut effects);
                }
                assert_eq!(
                    effects,
                    vec![crate::UiEffect::Execute {
                        owner: crikey_core::PluginId("geometry-fixture".into()),
                        item: crikey_core::ItemId("item-0".into()),
                        action: crikey_core::ActionId("run".into()),
                    }]
                );
            }
        }
    }

    /// The hint-line preference is the host's half of a frame too, and a
    /// provider's view model does not carry it.
    ///
    /// Without it in the overlay, a user who turned the hint line off would
    /// see it return on the first suggestion that arrived and stay off again
    /// as soon as they typed -- a setting that appears not to work rather than
    /// one that does nothing, which is worse.
    #[test]
    fn a_provider_frame_keeps_the_hint_line_the_host_last_published() {
        let mut mailbox = FrameMailbox::default();
        let mut host = view("", false);
        host.show_hints = false;
        record_overlay(&mut mailbox, 7, &host);

        // A provider builds its frame from results and defaults everything
        // else, so this is the frame the renderer would have drawn.
        let provider = view("term", false);
        assert!(provider.show_hints, "a provider frame defaults to showing them");
        assert!(
            !with_overlay(&mailbox, 7, &provider).show_hints,
            "a suggestion must not bring back a hint line the user turned off"
        );

        host.show_hints = true;
        record_overlay(&mut mailbox, 7, &host);
        assert!(
            with_overlay(&mailbox, 7, &provider).show_hints,
            "turning them back on is the host's to say, and it sticks too"
        );
    }

    /// The window's shape is the host's half of a frame for the same reason
    /// the hint line is: a provider knows nothing about it, so a suggestion
    /// would otherwise put the corners back the moment one arrived.
    #[test]
    fn a_provider_frame_keeps_the_window_shape_the_host_last_published() {
        let mut mailbox = FrameMailbox::default();
        let mut host = view("", false);
        host.rounded_corners = false;
        record_overlay(&mut mailbox, 7, &host);

        let provider = view("term", false);
        assert!(
            provider.rounded_corners,
            "a provider frame defaults to asking for them"
        );
        assert!(
            !with_overlay(&mailbox, 7, &provider).rounded_corners,
            "a suggestion must not round a window the user squared"
        );

        host.rounded_corners = true;
        record_overlay(&mut mailbox, 7, &host);
        assert!(
            with_overlay(&mailbox, 7, &provider).rounded_corners,
            "turning them back on is the host's to say, and it sticks too"
        );
    }

    /// An overlay belongs to the activation it was published for. A panel left
    /// open when the launcher was dismissed must not reappear over the next
    /// activation, which has published no host frame yet.
    #[test]
    fn a_provider_frame_ignores_an_overlay_from_an_earlier_session() {
        let mut mailbox = FrameMailbox::default();
        record_overlay(&mut mailbox, 7, &view("", true));

        assert!(
            !with_overlay(&mailbox, 8, &view("term", false)).settings_open,
            "a new activation starts with no panel until its host says otherwise"
        );
    }

    #[test]
    fn direct_provider_frames_cannot_cross_a_covered_root_lifetime() {
        let tracker = crikey_core::GenerationTracker::new();
        let old = tracker.advance();
        let fresh = tracker.advance();
        let mut root = view("term", false);
        root.generation = old;
        let mut mailbox = FrameMailbox::default();
        record_overlay(&mut mailbox, 7, &root);
        assert!(admits_results(&mailbox, 7, &root));

        let mut covered = root.clone();
        covered.settings_open = true;
        record_overlay(&mut mailbox, 7, &covered);
        assert!(!admits_results(&mailbox, 7, &root));
        let mut next = root.clone();
        next.generation = fresh;
        assert!(!admits_results(&mailbox, 7, &next));

        record_overlay(&mut mailbox, 7, &root);
        assert!(!admits_results(&mailbox, 7, &root));
        record_overlay(&mut mailbox, 7, &next);
        assert!(admits_results(&mailbox, 7, &next));
        assert!(!admits_results(&mailbox, 7, &root));

        record_overlay(&mut mailbox, 8, &root);
        assert!(admits_results(&mailbox, 8, &root), "retirement is session-local");
    }

    #[test]
    fn reopened_empty_launcher_rejects_late_results_until_the_host_admits_the_exact_query() {
        fn has_text(shape: &egui::Shape, needle: &str) -> bool {
            match shape {
                egui::Shape::Text(text) => text.galley.text().contains(needle),
                egui::Shape::Vec(shapes) => shapes.iter().any(|shape| has_text(shape, needle)),
                _ => false,
            }
        }
        fn paints(view: &ViewModel, needle: &str) -> bool {
            let frame = build_launcher_frame(
                &create_launcher_context(),
                RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(720.0, 520.0),
                    )),
                    ..Default::default()
                },
                view,
            );
            frame
                .output
                .shapes
                .iter()
                .any(|shape| has_text(&shape.shape, needle))
        }
        let state = SharedState::default();
        let first = state.claim_activation().unwrap();
        let tracker = crikey_core::GenerationTracker::new();
        let mut old = view_with_rows(1);
        old.query = "old query".into();
        old.generation = tracker.advance();
        Arc::make_mut(&mut old.rows)[0].label = "Old provider row".into();
        {
            let mut mailbox = lock_recover(&state.frames);
            assert!(
                !mailbox.publish(first, &old, FrameSource::Provider),
                "a provider cannot establish a query before the first host frame"
            );
            assert!(mailbox.latest.is_none());
            assert!(mailbox.publish(first, &old, FrameSource::Host));
        }
        assert!(state.claim_hide(first));
        state.clear_frames(first);
        let current = state.claim_activation().unwrap();
        let empty = view("", false);
        let mut fresh = old.clone();
        fresh.query = "fresh query".into();
        fresh.generation = tracker.advance();
        Arc::make_mut(&mut fresh.rows)[0].label = "Fresh provider row".into();
        let mut future = fresh.clone();
        future.generation = tracker.advance();
        Arc::make_mut(&mut future.rows)[0].label = "Unadmitted future row".into();
        {
            let mut mailbox = lock_recover(&state.frames);
            assert!(
                !mailbox.publish(current, &old, FrameSource::Provider),
                "reactivation cannot borrow the previous activation's admission"
            );
            assert!(mailbox.publish(current, &empty, FrameSource::Host));
            assert!(!mailbox.publish(current, &old, FrameSource::Provider));
            assert!(
                !mailbox.publish(current, &fresh, FrameSource::Provider),
                "even a newer answer must wait for its own host query frame"
            );
            assert!(
                !mailbox.publish(current, &empty, FrameSource::Provider),
                "a ZERO host frame admits no active provider query"
            );
            let displayed = &mailbox.latest.as_ref().unwrap().model;
            assert!(displayed.query.is_empty());
            assert!(displayed.rows.is_empty());
            assert!(!paints(displayed, "old query"));
            assert!(!paints(displayed, "Old provider row"));
            assert!(!paints(displayed, "Fresh provider row"));
            let mut host_query = fresh.clone();
            host_query.rows = Arc::default();
            assert!(mailbox.publish(current, &host_query, FrameSource::Host));
            assert!(mailbox.publish(current, &fresh, FrameSource::Provider));
            assert!(!mailbox.publish(current, &future, FrameSource::Provider));
            let displayed = &mailbox.latest.as_ref().unwrap().model;
            assert!(paints(displayed, "fresh query"));
            assert!(paints(displayed, "Fresh provider row"));
            assert!(!paints(displayed, "Old provider row"));
            assert!(!paints(displayed, "Unadmitted future row"));
        }
    }

    #[test]
    fn the_window_is_compact_until_there_are_rows_to_show() {
        let expanded = theme::DEFAULT_WINDOW_HEIGHT;

        assert_eq!(
            desired_window_height(
                &view("", false),
                expanded,
                &crate::appearance::ResolvedAppearance::default().palette.metrics
            ),
            theme::COMPACT_WINDOW_HEIGHT,
            "an untyped launcher must not stand at list height over the desktop"
        );
        assert_eq!(
            desired_window_height(
                &view("q", false),
                expanded,
                &crate::appearance::ResolvedAppearance::default().palette.metrics
            ),
            theme::COMPACT_WINDOW_HEIGHT,
            "typing is not a result: the field must not grow an empty panel under \
             itself while the providers are still answering"
        );
        assert_eq!(
            desired_window_height(
                &view("", true),
                expanded,
                &crate::appearance::ResolvedAppearance::default().palette.metrics
            ),
            expanded,
            "the settings surface needs the room even with nothing typed"
        );
        let mut page = view("", false);
        page.page = Some(crate::PageSurface {
            plugin: crikey_core::PluginId("demo".to_owned()),
            page_id: "page-1".to_owned(),
            plugin_name: "Demo Plugin".to_owned(),
            frame: Arc::new(crikey_core::PageFrame::default()),
            stale: false,
            answered: true,
            web_surface_id: None,
            web_frame: None,
            web_generation: 0,
            web_caret_area: None,
        });
        assert_eq!(
            desired_window_height(
                &page,
                expanded,
                &crate::appearance::ResolvedAppearance::default().palette.metrics
            ),
            expanded,
            "a page's extent is the plugin's to choose, so it gets the whole window"
        );
    }

    #[test]
    fn a_listed_window_is_as_tall_as_its_rows_and_no_taller() {
        let expanded = theme::DEFAULT_WINDOW_HEIGHT;

        let one = desired_window_height(
            &view_with_rows(1),
            expanded,
            &crate::appearance::ResolvedAppearance::default().palette.metrics,
        );
        let two = desired_window_height(
            &view_with_rows(2),
            expanded,
            &crate::appearance::ResolvedAppearance::default().palette.metrics,
        );
        assert_eq!(
            two - one,
            (theme::ROW_HEIGHT + theme::ROW_GAP) as u32,
            "each further result adds exactly one row and one gap"
        );
        assert!(
            one > theme::COMPACT_WINDOW_HEIGHT && one < expanded,
            "a single result neither leaves the window compact nor fills it: {one}"
        );
        assert_eq!(
            desired_window_height(
                &view_with_rows(500),
                expanded,
                &crate::appearance::ResolvedAppearance::default().palette.metrics
            ),
            expanded,
            "a long list scrolls inside the window rather than covering the screen"
        );
    }

    /// The lowest pixel a frame draws, ignoring the central panel's own
    /// background: that fills the window by definition and would report the
    /// window height back rather than the height of what was drawn in it.
    fn drawn_bottom(shape: &egui::Shape, canvas: egui::Color32) -> f32 {
        match shape {
            egui::Shape::Vec(shapes) => shapes
                .iter()
                .map(|shape| drawn_bottom(shape, canvas))
                .fold(f32::NEG_INFINITY, f32::max),
            egui::Shape::Rect(rect) if rect.fill == canvas => f32::NEG_INFINITY,
            other => {
                let bounds = other.visual_bounding_rect();
                if bounds.is_finite() {
                    bounds.max.y
                } else {
                    f32::NEG_INFINITY
                }
            }
        }
    }

    /// The frame `model` draws in a window of the launcher's width and
    /// `height`, which is how every clipping check here lays a frame out at
    /// exactly the height the launcher would have asked the window for.
    fn frame_at(model: &ViewModel, height: u32) -> NativeUiFrame {
        let input = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(
                    f32::from(theme::DEFAULT_WINDOW_WIDTH as u16),
                    f32::from(height as u16),
                ),
            )),
            ..Default::default()
        };
        build_launcher_frame(&create_launcher_context(), input, model)
    }

    /// The lowest pixel `frame` draws.
    fn frame_bottom(frame: &NativeUiFrame) -> f32 {
        let canvas = crate::appearance::ResolvedAppearance::default().palette.canvas;
        frame
            .output
            .shapes
            .iter()
            .map(|clipped| drawn_bottom(&clipped.shape, canvas))
            .fold(f32::NEG_INFINITY, f32::max)
    }

    /// The narrowest a result row may be in a 720-wide test window, in logical
    /// pixels: wider than any control the launcher draws inside a row, so a
    /// row's own rectangle can be told apart from theirs by width alone.
    const LIST_WIDTH_FLOOR: f32 = 600.0;

    /// The window height is arithmetic over [`theme::ROW_HEIGHT`] and
    /// [`theme::ROW_GAP`], and nothing in egui enforces that the rows it draws
    /// are that size. This lays real rows out and fails if they are not: the
    /// arithmetic and the drawing must not be able to drift apart.
    #[test]
    fn every_result_row_matches_the_pinned_row_metrics() {
        // A row is the full-width small-radius rectangle its frame paints: the
        // selected row paints it in the selection fill, the rest paint it
        // transparent, so the fill cannot be what identifies one. The width is
        // what separates a row from the buttons inside it and from the
        // footer's Settings button, which share the radius.
        fn row_rects(shape: &egui::Shape, out: &mut Vec<egui::Rect>) {
            match shape {
                egui::Shape::Rect(rect)
                    if rect.rounding.nw == theme::RADIUS_SMALL && rect.rect.width() > LIST_WIDTH_FLOOR =>
                {
                    out.push(rect.rect);
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| row_rects(shape, out)),
                _ => {}
            }
        }

        // Deliberately taller than the window ever is, so the list is not
        // capped and every row is laid out.
        let input = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(720.0, 2000.0),
            )),
            ..Default::default()
        };
        let frame = build_launcher_frame(&create_launcher_context(), input.clone(), &view_with_rows(3));
        let mut rects = Vec::new();
        for clipped in &frame.output.shapes {
            row_rects(&clipped.shape, &mut rects);
        }
        rects.sort_by(|left, right| left.min.y.total_cmp(&right.min.y));

        assert_eq!(rects.len(), 3, "three results are three rows");
        for rect in &rects {
            assert_eq!(
                rect.height(),
                theme::ROW_HEIGHT,
                "a row that is not ROW_HEIGHT tall puts the window height out"
            );
        }
        // Full width: every row spans the list, so the column is not ragged.
        let width = rects[0].width();
        for rect in &rects {
            assert_eq!(rect.width(), width, "rows must all be the same width");
        }
        assert!(
            width > LIST_WIDTH_FLOOR,
            "rows must span the 720-wide window, not shrink to their text: {width}"
        );
        for pair in rects.windows(2) {
            assert_eq!(
                pair[1].min.y - pair[0].min.y,
                theme::ROW_HEIGHT + theme::ROW_GAP,
                "the gap between rows must be exactly ROW_GAP"
            );
        }

        // A row carrying less text is still a row. The window height is
        // row-count arithmetic, so a short row would silently leave the last
        // result half outside the window.
        let mut sparse = view_with_rows(2);
        let bare: Vec<ResultRow> = sparse
            .rows
            .iter()
            .map(|row| ResultRow {
                description: String::new(),
                category: String::new(),
                ..row.clone()
            })
            .collect();
        sparse.rows = bare.into();
        let frame = build_launcher_frame(&create_launcher_context(), input, &sparse);
        let mut rects = Vec::new();
        for clipped in &frame.output.shapes {
            row_rects(&clipped.shape, &mut rects);
        }
        assert_eq!(rects.len(), 2);
        for rect in &rects {
            assert_eq!(
                rect.height(),
                theme::ROW_HEIGHT,
                "a row with no description must still be ROW_HEIGHT tall"
            );
        }
    }

    /// The selection is the only shape in the list.
    ///
    /// The rows are drawn as a list rather than as a stack of cards, which
    /// means the selection cannot rely on being a slightly different card any
    /// more: it is the one row that is filled and outlined at all. Giving every
    /// row a fill back would take the selection's only affordance away, and
    /// dropping the selected row's fill would leave the user with nothing at
    /// all to look at.
    #[test]
    fn the_selected_row_is_the_only_row_the_list_paints() {
        fn row_shapes<'a>(shape: &'a egui::Shape, out: &mut Vec<&'a egui::epaint::RectShape>) {
            match shape {
                egui::Shape::Rect(rect)
                    if rect.rounding.nw == theme::RADIUS_SMALL && rect.rect.width() > LIST_WIDTH_FLOOR =>
                {
                    out.push(rect);
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| row_shapes(shape, out)),
                _ => {}
            }
        }

        let mut model = view_with_rows(3);
        model.selected = 1;
        let frame = frame_at(&model, theme::DEFAULT_WINDOW_HEIGHT);
        let mut rows = Vec::new();
        for clipped in &frame.output.shapes {
            row_shapes(&clipped.shape, &mut rows);
        }
        rows.sort_by(|left, right| left.rect.min.y.total_cmp(&right.rect.min.y));
        assert_eq!(rows.len(), 3, "three results are three rows");

        let colors = &crate::appearance::ResolvedAppearance::default().palette;
        for (index, row) in rows.iter().enumerate() {
            if index == model.selected {
                assert_eq!(
                    row.fill, colors.accent_soft,
                    "the selected row must be filled, or nothing on screen says which row \
                     Enter would run"
                );
                assert_eq!(row.stroke.color, colors.accent, "and outlined in the accent");
                assert!(row.stroke.width >= 1.0, "with a stroke that is actually drawn");
            } else {
                assert_eq!(
                    row.fill,
                    egui::Color32::TRANSPARENT,
                    "an unselected row paints nothing: a fill on every row is what made the \
                     list a stack of cards and left the selection competing with it"
                );
                assert_eq!(
                    row.stroke,
                    Stroke::NONE,
                    "and it is not outlined either, for the same reason"
                );
            }
        }
    }

    /// The owner of the v0.1.6 window reported seeing "the top 5% of the 'x
    /// results'": the status line is the last thing [`draw_launcher`] draws,
    /// and the window was being sized to a sum that stopped above it.
    ///
    /// Row arithmetic on its own cannot catch that -- the rows were the right
    /// size all along -- so this measures the frame instead. It lays the frame
    /// out at exactly the height [`desired_window_height`] asks for and
    /// compares the lowest pixel the frame draws against that height.
    #[test]
    fn a_listed_window_leaves_the_status_line_room_to_be_read() {
        for rows in 1_usize..=3 {
            let model = view_with_rows(rows);
            let height = desired_window_height(
                &model,
                theme::DEFAULT_WINDOW_HEIGHT,
                &crate::appearance::ResolvedAppearance::default().palette.metrics,
            );
            let bottom = frame_bottom(&frame_at(&model, height));

            let needed = bottom + theme::PANEL_MARGIN;
            assert!(
                needed <= f32::from(height as u16),
                "{rows} results draw down to {bottom}, so the window needs {needed} and \
                 was only given {height}: the status line is cut off"
            );
            assert!(
                f32::from(height as u16) - needed < theme::ROW_HEIGHT,
                "{rows} results leave {} of empty window under the status line, which is \
                 more than a whole row",
                f32::from(height as u16) - needed
            );
        }
    }

    /// The same clipping check for the window the launcher opens with.
    ///
    /// [`theme::COMPACT_WINDOW_HEIGHT`] is the one height nothing computes: it
    /// is a pinned number that has to cover the query field, the footer and
    /// both panel margins, and every other height in the launcher is that
    /// number plus a list. Shrinking the field or the footer without shrinking
    /// it leaves an empty strip under the footer; shrinking it too far cuts the
    /// footer off in the window the user sees most.
    #[test]
    fn a_compact_window_leaves_room_for_the_field_and_the_footer() {
        let model = view("", false);
        assert_eq!(
            desired_window_height(
                &model,
                theme::DEFAULT_WINDOW_HEIGHT,
                &crate::appearance::ResolvedAppearance::default().palette.metrics
            ),
            theme::COMPACT_WINDOW_HEIGHT,
            "an untyped launcher is the compact window, or this tests the wrong height"
        );

        let window = f32::from(theme::COMPACT_WINDOW_HEIGHT as u16);
        let bottom = frame_bottom(&frame_at(&model, theme::COMPACT_WINDOW_HEIGHT));
        let needed = bottom + theme::PANEL_MARGIN;
        assert!(
            needed <= window,
            "the compact frame draws down to {bottom}, so it needs {needed} once the \
             panel's bottom margin is added and the window is only {window} tall: the \
             footer is cut off"
        );
        assert!(
            window - needed < theme::ROW_GAP,
            "the compact window is {} taller than what it draws, which is a strip of \
             empty canvas under the footer",
            window - needed
        );
    }

    /// Hiding the footer's hint line must not move a single pixel of the
    /// window's arithmetic.
    ///
    /// The footer's height is what [`STATUS_BLOCK_HEIGHT`] and therefore
    /// [`theme::COMPACT_WINDOW_HEIGHT`] are measured against, and the row still
    /// holds the `Settings` control -- the same one line of small text
    /// the hint label was. If dropping the label were ever to shrink the row,
    /// every window the launcher opens would carry a strip of dead canvas under
    /// its footer, and nothing about the setting itself would say why.
    #[test]
    fn hiding_the_hints_leaves_the_footer_and_the_window_height_alone() {
        let shown = view("", false);
        let mut hidden = view("", false);
        hidden.show_hints = false;

        assert_eq!(
            desired_window_height(
                &hidden,
                theme::DEFAULT_WINDOW_HEIGHT,
                &crate::appearance::ResolvedAppearance::default().palette.metrics
            ),
            desired_window_height(
                &shown,
                theme::DEFAULT_WINDOW_HEIGHT,
                &crate::appearance::ResolvedAppearance::default().palette.metrics
            ),
            "the hint line is not part of any height the launcher computes"
        );
        assert_eq!(
            frame_bottom(&frame_at(&hidden, theme::COMPACT_WINDOW_HEIGHT)),
            frame_bottom(&frame_at(&shown, theme::COMPACT_WINDOW_HEIGHT)),
            "a footer without its hint label must reach exactly as low as one with it"
        );
    }

    /// The same height, at the narrowest the user may drag the window to.
    ///
    /// The footer is text now, and text wraps: at some width the hint line and
    /// the settings control stop fitting side by side, and a footer that
    /// answers by taking a second line is a footer taller than the window
    /// reserves for it. The hints may wrap away, because they are a legend;
    /// the control may not, because the window height is arithmetic over it.
    #[test]
    fn the_footer_stays_one_line_at_the_narrowest_window() {
        let model = view("", false);
        let input = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(
                    f32::from(theme::MIN_WINDOW_WIDTH as u16),
                    f32::from(theme::COMPACT_WINDOW_HEIGHT as u16),
                ),
            )),
            ..Default::default()
        };
        let frame = build_launcher_frame(&create_launcher_context(), input, &model);

        let bottom = frame_bottom(&frame);
        let needed = bottom + theme::PANEL_MARGIN;
        let window = f32::from(theme::COMPACT_WINDOW_HEIGHT as u16);
        assert!(
            needed <= window,
            "at {} px wide the compact frame draws down to {bottom}, so it needs {needed} \
             and the window is only {window} tall: the footer wrapped",
            theme::MIN_WINDOW_WIDTH
        );
    }

    /// A search that matched nothing is sized like an untyped launcher, so it
    /// has to be laid out like one.
    ///
    /// The reported defect: the hint line sat on the bottom edge of the window
    /// with no margin under it. `desired_window_height` returns the compact
    /// height as soon as there are no rows, while the frame drew a result area
    /// for any non-empty query -- and `draw_results` floors the list at a
    /// minimum height, so the footer was pushed out of a window that had never
    /// reserved room for a list.
    #[test]
    fn a_search_that_found_nothing_keeps_the_margin_under_the_footer() {
        let model = view("no such thing", false);
        let height = desired_window_height(
            &model,
            theme::DEFAULT_WINDOW_HEIGHT,
            &crate::appearance::ResolvedAppearance::default().palette.metrics,
        );
        assert_eq!(
            height,
            theme::COMPACT_WINDOW_HEIGHT,
            "a search with no rows is the compact window, or this tests the wrong height"
        );

        let window = f32::from(height as u16);
        let bottom = frame_bottom(&frame_at(&model, height));
        let gap = window - bottom;
        assert!(
            (gap - theme::PANEL_MARGIN).abs() <= 1.0,
            "the frame draws down to {bottom} in a {window} tall window, leaving {gap} under \
             the footer where the panel's own margin is {}",
            theme::PANEL_MARGIN
        );
    }

    /// The same clipping check with the action list open.
    ///
    /// A long result set hides this: it clamps to the expanded height, which is
    /// tall enough for anything. It is the short list -- one result, its
    /// actions opened -- where the overlay has to be paid for out of the
    /// window's height, and where forgetting it pushes the status line off the
    /// bottom.
    #[test]
    fn opening_the_action_list_makes_room_for_it() {
        use crikey_core::{Action, ActionId};

        // The overlay's own height is checked by the clamped case; here it is
        // only in the way of the status line.

        for rows in 1_usize..=2 {
            let mut model = view_with_rows(rows);
            // A row with something to act on, which is what opens the overlay.
            let mut first = model.rows[0].clone();
            first.default_action = Some(Action {
                action_id: ActionId("run".to_owned()),
                label: "Run".to_owned(),
                description: String::new(),
                applicable_categories: Vec::new(),
                icon_reference: None,
                execution_policy: crikey_core::ExecutionPolicy::HostMediated,
            });
            first.alternate_actions = vec![Action {
                action_id: ActionId("reveal".to_owned()),
                label: "Reveal".to_owned(),
                description: String::new(),
                applicable_categories: Vec::new(),
                icon_reference: None,
                execution_policy: crikey_core::ExecutionPolicy::HostMediated,
            }];
            let mut all = model.rows.to_vec();
            all[0] = first;
            model.rows = all.into();
            model.action_panel = Some(Arc::new(crate::ActionPanel::new(
                crate::action_tree(&model.rows[model.selected], &model.command_management).unwrap(),
            )));

            let height = desired_window_height(
                &model,
                theme::DEFAULT_WINDOW_HEIGHT,
                &crate::appearance::ResolvedAppearance::default().palette.metrics,
            );
            let bottom = frame_bottom(&frame_at(&model, height));

            let needed = bottom + theme::PANEL_MARGIN;
            assert!(
                needed <= f32::from(height as u16),
                "{rows} results with the action list open draw down to {bottom}, so the \
                 window needs {needed} and was only given {height}: the overlay or the \
                 status line is cut off"
            );
        }
    }

    /// The v0.1.6 footer was cut off again, this time only once the list was
    /// long enough to matter: at 1600x1000 with 120 matches the window filled
    /// to [`theme::DEFAULT_WINDOW_HEIGHT`] and the "120 results" line showed
    /// nothing but its top few pixels.
    ///
    /// [`a_listed_window_leaves_the_status_line_room_to_be_read`] cannot see
    /// it: a short list is sized to fit, so the frame ends where it should and
    /// only the clamped case squeezes the footer out. This lays a clamped
    /// frame out at exactly the height [`desired_window_height`] asks for and
    /// asserts on the status line itself rather than on total content, because
    /// what went wrong is that the result list took the status line's room.
    #[test]
    fn a_clamped_window_still_leaves_the_status_line_room_to_be_read() {
        fn leaves<'a>(shape: &'a egui::Shape, out: &mut Vec<&'a egui::Shape>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| leaves(shape, out)),
                other => out.push(other),
            }
        }

        fn action(label: &str) -> crikey_core::Action {
            crikey_core::Action {
                action_id: crikey_core::ActionId(label.to_owned()),
                label: label.to_owned(),
                description: "does a thing".to_owned(),
                applicable_categories: Vec::new(),
                icon_reference: None,
                execution_policy: crikey_core::ExecutionPolicy::HostMediated,
            }
        }

        // A structured sheet has a fixed height and scrolls its bounded entries.

        for actions_open in [false, true] {
            // Far more results than the window can hold: this is the case the
            // owner reported, and the one where the list is capped rather than
            // sized to fit.
            let mut model = view_with_rows(120);
            let rows: Vec<ResultRow> = model
                .rows
                .iter()
                .map(|row| ResultRow {
                    default_action: Some(action("Launch")),
                    alternate_actions: vec![action("Open folder"), action("Copy path")],
                    ..row.clone()
                })
                .collect();
            model.rows = rows.into();
            model.action_panel = actions_open.then(|| {
                Arc::new(crate::ActionPanel::new(
                    crate::action_tree(&model.rows[model.selected], &model.command_management).unwrap(),
                ))
            });

            let height = desired_window_height(
                &model,
                theme::DEFAULT_WINDOW_HEIGHT,
                &crate::appearance::ResolvedAppearance::default().palette.metrics,
            );
            assert_eq!(
                height,
                theme::DEFAULT_WINDOW_HEIGHT,
                "120 results must clamp the window, or this tests the wrong case"
            );
            let frame = frame_at(&model, height);
            let mut shapes = Vec::new();
            for clipped in &frame.output.shapes {
                leaves(&clipped.shape, &mut shapes);
            }
            let canvas = crate::appearance::ResolvedAppearance::default().palette.canvas;
            // Every rectangle the frame paints except the panel's own
            // background, which is the window and would answer every question
            // here with the window's own edges.
            let mut rects: Vec<egui::Rect> = shapes
                .iter()
                .filter_map(|shape| match shape {
                    egui::Shape::Rect(rect) if rect.fill != canvas => Some(rect.rect),
                    _ => None,
                })
                .collect();
            rects.sort_by(|left, right| left.min.y.total_cmp(&right.min.y));

            // The footer paints no rectangle any more -- it is two runs of
            // text -- so it is found as the lowest text the frame draws, and
            // its height is the union of everything sharing that line. The
            // rectangles above are still what proves nothing else is down
            // there.
            let mut lines: Vec<egui::Rect> = shapes
                .iter()
                .filter_map(|shape| match shape {
                    egui::Shape::Text(text) => Some(egui::Rect::from_min_size(
                        text.pos,
                        egui::vec2(text.galley.rect.width(), text.galley.rect.height()),
                    )),
                    _ => None,
                })
                .collect();
            lines.sort_by(|left, right| left.min.y.total_cmp(&right.min.y));
            let last = lines
                .last()
                .copied()
                .expect("a listed frame paints the footer text");
            let footer = lines
                .iter()
                .filter(|line| line.min.y >= last.min.y - 1.0)
                .fold(last, |joined, line| joined.union(*line));
            // Where a rectangle *starts*, not where it ends: the last row of a
            // clamped list is cut off by the scroll area's clip rect, so its
            // rectangle reaches under the footer while none of it is drawn
            // there.
            assert!(
                rects.iter().filter(|rect| rect.min.y >= footer.min.y).count() == 0,
                "nothing but text belongs in the footer, found {:?}",
                rects
                    .iter()
                    .filter(|rect| rect.min.y >= footer.min.y)
                    .collect::<Vec<_>>()
            );
            let status_bottom = footer.max.y;

            let window = f32::from(height as u16);
            let needed = status_bottom + theme::PANEL_MARGIN;
            assert!(
                needed <= window,
                "with actions_open={actions_open} the status row ends at {status_bottom}, so \
                 the window needs {needed} once the panel's bottom margin is added and it is \
                 only {window} tall: the status line is cut off"
            );
            assert!(
                window - needed < theme::ROW_HEIGHT,
                "with actions_open={actions_open} the list gave up {} px it could have shown \
                 results in, which is more than a whole row",
                window - needed
            );

            // The room [`draw_results`] gives up for the footer is only honest
            // while the footer is that tall. The button is snapped to a pixel
            // grid, hence the tolerance.
            assert!(
                (footer.height() - STATUS_BLOCK_HEIGHT).abs() <= 1.0,
                "the footer occupies {}, not the STATUS_BLOCK_HEIGHT of {} that \
                 draw_results reserves for it",
                footer.height(),
                STATUS_BLOCK_HEIGHT
            );
            if actions_open {
                // Two sheets stand on the canvas: the query field and, under
                // the list, the action overlay. Neither is outlined any more,
                // so they are found by fill and radius, and the overlay is the
                // lower of the two.
                let surface = crate::appearance::ResolvedAppearance::default().palette.surface;
                let mut sheets: Vec<egui::Rect> = shapes
                    .iter()
                    .filter_map(|shape| match shape {
                        egui::Shape::Rect(rect)
                            if rect.fill == surface && rect.rounding.nw == theme::RADIUS_MEDIUM =>
                        {
                            Some(rect.rect)
                        }
                        _ => None,
                    })
                    .collect();
                sheets.sort_by(|left, right| left.min.y.total_cmp(&right.min.y));
                assert_eq!(
                    sheets.len(),
                    2,
                    "a frame with the action list open draws the query field and the \
                     overlay, not {sheets:?}"
                );
                assert_eq!(
                    sheets[1].height(),
                    actions_overlay_height(),
                    "the action sheet must match the height reserved above the footer"
                );
            }
        }
    }
}

#[cfg(test)]
mod web_input_tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::process::{Command, Stdio};
    #[cfg(target_os = "linux")]
    use winit::platform::x11::EventLoopBuilderExtX11;

    fn native_web_view() -> ViewModel {
        let mut launcher = crate::LauncherViewModel::new();
        launcher.activate();
        let mut view = launcher.frame().expect("visible launcher");
        view.page = Some(PageSurface {
            plugin: crikey_core::PluginId("demo".to_owned()),
            page_id: "web".to_owned(),
            plugin_name: "Demo".to_owned(),
            frame: Arc::new(PageFrame {
                web: Some(crikey_core::PageWebSurface {
                    url: "https://example.invalid/".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            stale: false,
            answered: true,
            web_surface_id: Some(41),
            web_frame: None,
            web_generation: 0,
            web_caret_area: None,
        });
        view
    }

    #[test]
    fn native_document_copies_update_chrome_without_replaying_or_activating_it() {
        let context = create_launcher_context();
        let view = native_web_view();
        let input = |events| RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(720.0, 420.0),
            )),
            focused: true,
            events,
            ..Default::default()
        };
        let _ = build_launcher_frame_with_transparency(
            &context,
            input(Vec::new()),
            &view,
            false,
            true,
            &mut crate::typed_input::TypedEditor::default(),
            &mut Vec::new(),
        );
        let inside = web_page_geometry(&context).expect("measured page").rect.center();
        for events in [
            vec![egui::Event::PointerMoved(egui::pos2(1.0, 1.0))],
            vec![egui::Event::PointerMoved(inside)],
            vec![egui::Event::PointerGone],
        ] {
            let expected = events.iter().find_map(|event| match event {
                egui::Event::PointerMoved(position) => Some(*position),
                _ => None,
            });
            let frame = build_launcher_frame_with_transparency(
                &context,
                input(events),
                &view,
                false,
                true,
                &mut crate::typed_input::TypedEditor::default(),
                &mut Vec::new(),
            );
            assert_eq!(context.input(|state| state.pointer.hover_pos()), expected);
            assert!(
                !frame
                    .commands
                    .iter()
                    .any(|command| matches!(command, UiCommand::WebInput(_) | UiCommand::WebIme(_))),
                "native-owned input must not be replayed through the egui fallback"
            );
        }
        for key in [egui::Key::Tab, egui::Key::Enter, egui::Key::Space] {
            let frame = build_launcher_frame_with_transparency(
                &context,
                input(vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }]),
                &view,
                false,
                true,
                &mut crate::typed_input::TypedEditor::default(),
                &mut Vec::new(),
            );
            assert!(
                frame.commands.is_empty(),
                "native-owned key copies cannot replay document input or activate host chrome"
            );
        }
    }

    #[test]
    fn native_touch_preserves_capture_and_primary_contact_ownership() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(100.0, 80.0));
        let inside = rect.center();
        let outside = rect.max + egui::vec2(5.0, 6.0);
        let touch = |id, phase, pos: egui::Pos2| Touch {
            device_id: winit::event::DeviceId::dummy(),
            id,
            phase,
            location: PhysicalPosition::new(f64::from(pos.x) * 2.0, f64::from(pos.y) * 2.0),
            force: None,
        };
        for terminal in [TouchPhase::Ended, TouchPhase::Cancelled] {
            let mut pointer = WebPointerState::default();
            pointer.set_surface(Some(41));
            let mut inputs = Vec::new();
            for event in [
                touch(7, TouchPhase::Started, inside),
                touch(8, TouchPhase::Started, inside),
                touch(7, TouchPhase::Moved, outside),
                touch(8, TouchPhase::Ended, inside),
                touch(7, terminal, outside),
            ] {
                inputs.extend(
                    pointer
                        .native_touch_input(rect, &event, 2.0, 10, 0)
                        .into_iter()
                        .flatten(),
                );
            }
            let buttons: Vec<_> = inputs
                .iter()
                .filter_map(|input| match input {
                    WebSurfaceInput::PointerButton { pressed, x, y, .. } => Some((*pressed, *x, *y)),
                    _ => None,
                })
                .collect();
            let release = if terminal == TouchPhase::Cancelled {
                (false, -1.0, -1.0)
            } else {
                (false, rect.width() + 5.0, rect.height() + 6.0)
            };
            assert_eq!(
                buttons,
                vec![(true, inside.x - rect.min.x, inside.y - rect.min.y), release],
                "one contact owns exactly one press/release at the current scale"
            );
            assert!(!pointer.captured());
            let restarted =
                pointer.native_touch_input(rect, &touch(9, TouchPhase::Started, inside), 2.0, 11, 0);
            assert!(matches!(
                restarted[1],
                Some(WebSurfaceInput::PointerButton { pressed: true, .. })
            ));

            // An engine replacement retires the contact. Its late end cannot
            // release a button or activate anything in the replacement.
            pointer.set_surface(Some(42));
            assert_eq!(
                pointer.native_touch_input(rect, &touch(9, TouchPhase::Ended, inside), 2.0, 12, 0),
                [None, None]
            );
            pointer.position = Some(inside);
            assert!(pointer.button(rect, WEB_POINTER_BUTTON_LEFT, true).is_some());
            assert_eq!(
                pointer.native_touch_input(rect, &touch(10, TouchPhase::Started, inside), 2.0, 13, 0),
                [None, None],
                "a contact must not steal a physical mouse drag"
            );
            assert!(pointer.button(rect, WEB_POINTER_BUTTON_LEFT, false).is_some());
            pointer.scrolling = true;
            assert_eq!(
                pointer.native_touch_input(rect, &touch(11, TouchPhase::Started, inside), 2.0, 14, 0),
                [None, None],
                "a contact must not steal an active physical scroll gesture"
            );
        }
    }

    #[test]
    fn native_chrome_touch_cannot_claim_or_release_the_document_contact() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(100.0, 80.0));
        let inside = rect.center();
        let touch = |id, phase, pos: egui::Pos2| Touch {
            device_id: winit::event::DeviceId::dummy(),
            id,
            phase,
            location: PhysicalPosition::new(f64::from(pos.x) * 2.0, f64::from(pos.y) * 2.0),
            force: None,
        };
        for start in [
            rect.max + egui::vec2(5.0, 6.0),
            egui::pos2(f32::NAN, inside.y),
            egui::pos2(inside.x, f32::INFINITY),
        ] {
            let mut pointer = WebPointerState::default();
            pointer.set_surface(Some(41));
            pointer.position = Some(inside);
            assert!(pointer.motion(rect).is_some());
            assert_eq!(
                pointer.native_touch_input(rect, &touch(6, TouchPhase::Started, start), 2.0, 10, 0),
                [None, None]
            );
            assert_eq!(
                pointer.touch_id, None,
                "an outside/invalid start cannot own the document"
            );
            assert_eq!(
                pointer.position,
                Some(inside),
                "rejected starts cannot replace pointer position"
            );
            assert!(pointer.hovered, "rejected starts cannot clear document hover");
            assert_eq!(
                pointer.native_touch_input(rect, &touch(6, TouchPhase::Moved, inside), 2.0, 11, 0),
                [None, None],
                "moving a chrome-started contact inside cannot admit it"
            );
            let accepted =
                pointer.native_touch_input(rect, &touch(7, TouchPhase::Started, inside), 2.0, 12, 0);
            assert!(
                matches!(
                    accepted[1],
                    Some(WebSurfaceInput::PointerButton {
                        surface_id: 41,
                        pressed: true,
                        ..
                    })
                ),
                "the distinct inside-started contact must remain admissible"
            );
            assert_eq!(
                pointer.native_touch_input(rect, &touch(6, TouchPhase::Ended, inside), 2.0, 13, 0),
                [None, None],
                "the original outside contact cannot release the admitted contact"
            );
            assert!(pointer.captured());
            let released = pointer.native_touch_input(rect, &touch(7, TouchPhase::Ended, inside), 2.0, 14, 0);
            assert!(matches!(
                released[0],
                Some(WebSurfaceInput::PointerButton {
                    surface_id: 41,
                    pressed: false,
                    ..
                })
            ));
            assert!(!pointer.captured());
        }
    }

    #[test]
    fn native_buffered_touch_never_replays_or_retargets_a_replacement_document() {
        for surface_id in [Some(41), Some(42), None] {
            let context = create_launcher_context();
            let mut view = native_web_view();
            let input = |events| RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 420.0),
                )),
                focused: true,
                events,
                ..Default::default()
            };
            let _ = build_launcher_frame_with_transparency(
                &context,
                input(Vec::new()),
                &view,
                false,
                true,
                &mut crate::typed_input::TypedEditor::default(),
                &mut Vec::new(),
            );
            let inside = web_page_geometry(&context).expect("measured page").rect.center();
            // These copies arrived while surface 41 was current, before the
            // next redraw accepted a replacement or pending declaration.
            let events = vec![
                egui::Event::Touch {
                    device_id: egui::TouchDeviceId(5),
                    id: egui::TouchId(7),
                    phase: egui::TouchPhase::Start,
                    pos: inside,
                    force: None,
                },
                egui::Event::PointerMoved(inside),
                egui::Event::PointerButton {
                    pos: inside,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            view.page.as_mut().expect("web page").web_surface_id = surface_id;
            context.options_mut(|options| options.max_passes = 3.try_into().expect("nonzero passes"));
            let passes = AtomicU64::new(0);
            context.on_end_pass(
                "native touch ownership regression",
                Arc::new(move |context| {
                    if passes.fetch_add(1, Ordering::Relaxed) < 2 {
                        context.request_discard("exercise native touch copies across layout passes");
                    }
                }),
            );
            let frame = build_launcher_frame_with_transparency(
                &context,
                input(events),
                &view,
                false,
                true,
                &mut crate::typed_input::TypedEditor::default(),
                &mut Vec::new(),
            );
            assert!(
                !frame
                    .commands
                    .iter()
                    .any(|command| matches!(command, UiCommand::WebInput(_) | UiCommand::WebIme(_))),
                "native copies must not dispatch again under surface {surface_id:?}"
            );
        }
    }

    /// Uses a real native window/GPU surface and the actual application event
    /// dispatcher with injected touch/IME and one XTEST keyboard event.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an X11 display, xdotool, and a working GPU surface"]
    fn native_touch_dispatch_precedes_ime_and_cannot_retarget_after_redraw() {
        struct Smoke {
            application: NativeApplication<Box<dyn FnMut(NativeLauncherEvent)>>,
            handle: NativeLauncherHandle,
            commands: Arc<Mutex<Vec<UiCommand>>>,
            ime_replacement: Arc<Mutex<Option<ViewModel>>>,
            ime_view: Option<ViewModel>,
            input_deadline: Option<Instant>,
        }
        impl ApplicationHandler<NativeEvent> for Smoke {
            fn resumed(&mut self, event_loop: &ActiveEventLoop) {
                self.application.resumed(event_loop);
                assert!(self.application.terminal_error.is_none());
                let mut view = native_web_view();
                let page = view.page.as_mut().expect("web page");
                page.web_generation = 1;
                page.web_frame = Some(Arc::new(WebSurfaceFrame {
                    surface_id: 41,
                    generation: 1,
                    pixel_width: 1,
                    pixel_height: 1,
                    rgba8: Arc::from([32, 96, 160, 255]),
                }));
                let session = self.handle.shared.claim_activation().expect("new activation");
                self.handle.submit_frame(&view).expect("publish initial frame");
                self.application.user_event(
                    event_loop,
                    NativeEvent::Activate {
                        session,
                        requested_at: Instant::now(),
                    },
                );
                let draw = self
                    .application
                    .graphics
                    .as_mut()
                    .expect("graphics")
                    .draw(&view)
                    .expect("present initial raster");
                assert!(draw.presented_at.is_some(), "the real surface must present");
                lock_recover(&self.commands).clear();
                let window_id = self.application.graphics.as_ref().expect("graphics").window.id();
                let rect = self.application.web_page_rect(41).expect("measured web page");
                let scale = self.application.web_pixels_per_point();
                let touch_at = |id, phase, position: egui::Pos2| {
                    WindowEvent::Touch(Touch {
                        device_id: winit::event::DeviceId::dummy(),
                        id,
                        phase,
                        location: PhysicalPosition::new(
                            f64::from(position.x) * scale,
                            f64::from(position.y) * scale,
                        ),
                        force: None,
                    })
                };
                let touch = |id, phase| touch_at(id, phase, rect.center());
                self.application.window_event(
                    event_loop,
                    window_id,
                    WindowEvent::CursorMoved {
                        device_id: winit::event::DeviceId::dummy(),
                        position: PhysicalPosition::new(
                            f64::from(rect.center().x) * scale,
                            f64::from(rect.center().y) * scale,
                        ),
                    },
                );
                lock_recover(&self.commands).clear();
                self.application.window_event(
                    event_loop,
                    window_id,
                    touch_at(6, TouchPhase::Started, rect.max + egui::vec2(5.0, 6.0)),
                );
                self.application
                    .window_event(event_loop, window_id, touch(6, TouchPhase::Moved));
                assert!(
                    lock_recover(&self.commands).is_empty(),
                    "a chrome-started contact cannot enter the document"
                );
                self.application
                    .window_event(event_loop, window_id, touch(7, TouchPhase::Started));
                self.application
                    .window_event(event_loop, window_id, touch(6, TouchPhase::Ended));
                assert!(
                    self.application.web_pointer.captured(),
                    "the chrome contact cannot release the inside contact"
                );
                self.application.window_event(
                    event_loop,
                    window_id,
                    WindowEvent::Ime(Ime::Commit("after-touch".to_owned())),
                );
                {
                    let commands = lock_recover(&self.commands);
                    assert!(
                        matches!(commands.as_slice(), [
                        UiCommand::WebInput(WebSurfaceInput::PointerMove { surface_id: 41, .. }),
                        UiCommand::WebInput(WebSurfaceInput::PointerButton { surface_id: 41, pressed: true, .. }),
                        UiCommand::WebIme(WebImeEvent::Commit { surface_id: 41, text }),
                    ] if text == "after-touch"),
                        "native touch must dispatch before the following IME event: {commands:?}"
                    );
                }
                self.application.window_event(
                    event_loop,
                    window_id,
                    WindowEvent::MouseInput {
                        device_id: winit::event::DeviceId::dummy(),
                        state: ElementState::Released,
                        button: MouseButton::Left,
                    },
                );
                assert!(
                    self.application.web_pointer.captured(),
                    "a mouse release cannot release touch capture"
                );
                assert_eq!(lock_recover(&self.commands).len(), 3);
                self.application
                    .window_event(event_loop, window_id, touch(7, TouchPhase::Ended));
                lock_recover(&self.commands).clear();
                for state in [ElementState::Pressed, ElementState::Released] {
                    self.application.window_event(
                        event_loop,
                        window_id,
                        WindowEvent::MouseInput {
                            device_id: winit::event::DeviceId::dummy(),
                            state,
                            button: MouseButton::Left,
                        },
                    );
                }
                assert!(
                    matches!(
                        lock_recover(&self.commands).as_slice(),
                        [
                            UiCommand::WebInput(WebSurfaceInput::PointerButton { pressed: true, .. }),
                            UiCommand::WebInput(WebSurfaceInput::PointerButton { pressed: false, .. }),
                        ]
                    ),
                    "stationary mouse input must resume after touch ends"
                );
                self.application
                    .window_event(event_loop, window_id, touch(9, TouchPhase::Started));

                let page = view.page.as_mut().expect("web page");
                page.web_surface_id = Some(42);
                page.web_frame = None;
                self.handle.submit_frame(&view).expect("publish replacement");
                assert!(self.application.accept_latest_frame(session, false));
                lock_recover(&self.commands).clear();
                self.application.redraw(event_loop);
                self.application
                    .window_event(event_loop, window_id, touch(9, TouchPhase::Ended));
                assert!(
                    !lock_recover(&self.commands)
                        .iter()
                        .any(|command| matches!(command, UiCommand::WebInput(_) | UiCommand::WebIme(_))),
                    "queued copies and a late end must not target the replacement"
                );

                // Pending declarations own no contacts. Admission must not
                // replay the pending start that egui buffered for chrome.
                view.page.as_mut().expect("web page").web_surface_id = None;
                self.handle
                    .submit_frame(&view)
                    .expect("publish pending declaration");
                assert!(self.application.accept_latest_frame(session, false));
                self.application
                    .window_event(event_loop, window_id, touch(8, TouchPhase::Started));
                view.page.as_mut().expect("web page").web_surface_id = Some(43);
                self.handle.submit_frame(&view).expect("publish admitted surface");
                assert!(self.application.accept_latest_frame(session, false));
                lock_recover(&self.commands).clear();
                self.application.redraw(event_loop);
                self.application
                    .window_event(event_loop, window_id, touch(8, TouchPhase::Ended));
                assert!(
                    !lock_recover(&self.commands)
                        .iter()
                        .any(|command| matches!(command, UiCommand::WebInput(_) | UiCommand::WebIme(_))),
                    "admission cannot replay pending contacts"
                );

                // Hiding retires both the native capture and the buffered
                // egui copies, even when the retained window is immediately
                // reactivated before its old contact finishes.
                self.application
                    .window_event(event_loop, window_id, touch(13, TouchPhase::Started));
                assert!(self.handle.shared.claim_hide(session));
                self.application
                    .user_event(event_loop, NativeEvent::Hide { session });
                assert!(self.application.active_session.is_none());
                view.page.as_mut().expect("web page").web_surface_id = Some(44);
                let reopened = self.handle.shared.claim_activation().expect("reactivation");
                self.handle.submit_frame(&view).expect("publish reactivated page");
                self.application.user_event(
                    event_loop,
                    NativeEvent::Activate {
                        session: reopened,
                        requested_at: Instant::now(),
                    },
                );
                lock_recover(&self.commands).clear();
                self.application.redraw(event_loop);
                self.application
                    .window_event(event_loop, window_id, touch(13, TouchPhase::Ended));
                assert!(
                    !lock_recover(&self.commands)
                        .iter()
                        .any(|command| matches!(command, UiCommand::WebInput(_) | UiCommand::WebIme(_))),
                    "a hidden activation's contact cannot reach the reopened page"
                );
                lock_recover(&self.commands).clear();
                for phase in [TouchPhase::Started, TouchPhase::Ended] {
                    self.application
                        .window_event(event_loop, window_id, touch(14, phase));
                }
                assert!(
                    matches!(
                        lock_recover(&self.commands).as_slice(),
                        [
                            UiCommand::WebInput(WebSurfaceInput::PointerMove { surface_id: 44, .. }),
                            UiCommand::WebInput(WebSurfaceInput::PointerButton {
                                surface_id: 44,
                                pressed: true,
                                ..
                            }),
                            UiCommand::WebInput(WebSurfaceInput::PointerButton {
                                surface_id: 44,
                                pressed: false,
                                ..
                            }),
                            UiCommand::WebInput(WebSurfaceInput::PointerMove { surface_id: 44, .. }),
                        ]
                    ),
                    "reactivation must admit exactly one fresh contact"
                );

                assert!(self.application.terminal_error.is_none());
                self.ime_view = Some(view);
                // Capture one real XTEST keyboard event, then replay that event
                // synchronously after each callback transition. This keeps an
                // unrelated queued platform Ime::Disabled from masking stale
                // composition before the next native keyboard consumer.
                let mut injector = Command::new("xdotool")
                    .args([
                        "search",
                        "--sync",
                        "--onlyvisible",
                        "--name",
                        &format!("^CriKey PR8R6 UI input regression {}$", std::process::id()),
                        "windowfocus",
                        "--sync",
                        "key",
                        "Return",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .spawn()
                    .expect("xdotool must inject a real Enter key");
                let injection_deadline = Instant::now() + Duration::from_secs(5);
                let status = loop {
                    if let Some(status) = injector.try_wait().expect("observe xdotool injection") {
                        break status;
                    }
                    if Instant::now() >= injection_deadline {
                        let _ = injector.kill();
                        let _ = injector.wait();
                        panic!("xdotool did not find and focus the test window within five seconds");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                };
                assert!(status.success(), "xdotool Enter injection must succeed");
                self.input_deadline = Some(Instant::now() + Duration::from_secs(5));
            }

            fn window_event(
                &mut self,
                event_loop: &ActiveEventLoop,
                window_id: WindowId,
                event: WindowEvent,
            ) {
                if !matches!(
                    &event,
                    WindowEvent::KeyboardInput { event, is_synthetic: false, .. }
                        if event.state == ElementState::Pressed
                            && event.logical_key == Key::Named(NamedKey::Enter)
                ) {
                    return;
                }
                let Some(view) = self.ime_view.take() else {
                    return;
                };
                let session = self.application.active_session.expect("reactivated session");
                // A failed preedit delivery can close the page in the host
                // callback. The next native key must reach the query, not be
                // suppressed by the retired document's composition.
                for replacement_id in [Some(44), None, Some(45)] {
                    self.handle.submit_frame(&view).expect("restore web owner");
                    assert!(self.application.accept_latest_frame(session, false));
                    self.application.window_event(
                        event_loop,
                        window_id,
                        WindowEvent::Ime(Ime::Commit(String::new())),
                    );
                    let mut replacement = view.clone();
                    if let Some(surface_id) = replacement_id {
                        replacement.page.as_mut().expect("web page").web_surface_id = Some(surface_id);
                    } else {
                        replacement.page = None;
                    }
                    *lock_recover(&self.ime_replacement) = Some(replacement);
                    lock_recover(&self.commands).clear();
                    self.application.window_event(
                        event_loop,
                        window_id,
                        WindowEvent::Ime(Ime::Preedit("retired-preedit".to_owned(), Some((15, 15)))),
                    );
                    self.application
                        .window_event(event_loop, window_id, event.clone());
                    let commands = lock_recover(&self.commands);
                    match replacement_id {
                        None => assert!(
                            matches!(
                                commands.as_slice(),
                                [
                                    UiCommand::WebIme(WebImeEvent::Preedit { surface_id: 44, .. }),
                                    UiCommand::ExecuteDefault,
                                ]
                            ),
                            "the query must receive Enter after the old page's preedit: {commands:?}"
                        ),
                        Some(expected_id) => assert!(
                            matches!(
                                commands.as_slice(),
                                [
                                    UiCommand::WebIme(WebImeEvent::Preedit { surface_id: 44, .. }),
                                    UiCommand::WebInput(WebSurfaceInput::Key {
                                        surface_id,
                                        pressed: true,
                                        keysym: 0xff0d,
                                        ..
                                    }),
                                ] if *surface_id == expected_id
                            ),
                            "Enter must follow preedit and target the current document: {commands:?}"
                        ),
                    }
                }
                // Linux does not send preedit to egui. Exercise the actual
                // NativeApplication fence with native preedit/key/commit
                // ordering, including a redraw before the composition ends.
                for redraw_during_composition in [false, true] {
                    let mut launcher = crate::LauncherViewModel::new();
                    launcher.activate();
                    launcher.set_query_recall(vec!["previous submission".into(), "older submission".into()]);
                    let recall = launcher.frame().expect("recall frame");
                    self.handle.submit_frame(&recall).expect("publish recall picker");
                    assert!(self.application.accept_latest_frame(session, false));
                    self.application
                        .graphics
                        .as_mut()
                        .expect("graphics")
                        .draw(&recall)
                        .expect("focus real query editor");
                    lock_recover(&self.commands).clear();
                    self.application.window_event(
                        event_loop,
                        window_id,
                        WindowEvent::Ime(Ime::Preedit("に".into(), Some((3, 3)))),
                    );
                    let mut arrow = event.clone();
                    if let WindowEvent::KeyboardInput { event: key, .. } = &mut arrow {
                        key.logical_key = Key::Named(NamedKey::ArrowDown);
                        key.physical_key = PhysicalKey::Code(winit::keyboard::KeyCode::ArrowDown);
                        key.text = None;
                    }
                    self.application.window_event(event_loop, window_id, arrow);
                    if redraw_during_composition {
                        self.application.redraw(event_loop);
                        assert!(
                            lock_recover(&self.commands).is_empty(),
                            "candidate arrows belong to native IME, not recall"
                        );
                    }
                    self.application
                        .window_event(event_loop, window_id, event.clone());
                    self.application.window_event(
                        event_loop,
                        window_id,
                        WindowEvent::Ime(Ime::Commit("日本".into())),
                    );
                    self.application.redraw(event_loop);
                    let commands = std::mem::take(&mut *lock_recover(&self.commands));
                    assert!(matches!(commands.as_slice(), [UiCommand::SetQuery(text)] if text == "日本"),
                        "native composition may only commit query text, never navigate/accept recall: {commands:?}");
                    for command in commands {
                        let _ = launcher.apply(command);
                    }
                    assert_eq!(launcher.frame().expect("committed query").query, "日本");
                }
                assert!(self.application.terminal_error.is_none());
                event_loop.exit();
            }

            fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
                if self.ime_view.is_some() {
                    let deadline = self.input_deadline.expect("keyboard delivery deadline");
                    assert!(
                        Instant::now() < deadline,
                        "the native Enter event was not delivered"
                    );
                    event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                }
            }
        }
        let mut builder = EventLoop::<NativeEvent>::with_user_event();
        let event_loop = builder
            .with_x11()
            .with_any_thread(true)
            .build()
            .expect("X11 event loop");
        let handle = NativeLauncherHandle {
            proxy: Arc::new(EventProxy::new(event_loop.create_proxy())),
            shared: Arc::new(SharedState::default()),
        };
        let commands = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&commands);
        let ime_replacement: Arc<Mutex<Option<ViewModel>>> = Arc::new(Mutex::new(None));
        let callback_replacement = Arc::clone(&ime_replacement);
        let callback_handle = handle.clone();
        let callback: Box<dyn FnMut(NativeLauncherEvent)> = Box::new(move |event| {
            if let NativeLauncherEvent::Command { command, .. } = event {
                if matches!(&command, UiCommand::WebIme(WebImeEvent::Preedit { .. })) {
                    if let Some(replacement) = lock_recover(&callback_replacement).take() {
                        callback_handle
                            .submit_frame(&replacement)
                            .expect("publish the host callback's next owner");
                    }
                }
                lock_recover(&observed).push(command);
            }
        });
        let mut smoke = Smoke {
            application: NativeApplication::new(
                NativeLauncherConfig {
                    title: format!("CriKey PR8R6 UI input regression {}", std::process::id()),
                    ..NativeLauncherConfig::default()
                },
                handle.clone(),
                callback,
            ),
            handle,
            commands,
            ime_replacement,
            ime_view: None,
            input_deadline: None,
        };
        event_loop.run_app(&mut smoke).expect("native smoke loop");
    }

    #[test]
    fn native_keysyms_preserve_layout_locations_locks_and_raw_xkb_values() {
        assert_eq!(x_keysym(Key::Character("A"), KeyLocation::Standard), 0x41);
        assert_eq!(x_keysym(Key::Character("é"), KeyLocation::Standard), 0xe9);
        assert_eq!(x_keysym(Key::Character("λ"), KeyLocation::Standard), 0x0100_03bb);
        assert_eq!(
            x_keysym(Key::Named(NamedKey::CapsLock), KeyLocation::Standard),
            0xffe5
        );
        assert_eq!(
            x_keysym(Key::Named(NamedKey::NumLock), KeyLocation::Standard),
            0xff7f
        );
        assert_eq!(x_keysym(Key::Named(NamedKey::Shift), KeyLocation::Right), 0xffe2);
        assert_eq!(
            x_keysym(Key::Named(NamedKey::Control), KeyLocation::Right),
            0xffe4
        );
        assert_eq!(
            x_keysym(Key::Named(NamedKey::AltGraph), KeyLocation::Right),
            0xfe03
        );
        assert_eq!(x_keysym(Key::Named(NamedKey::Meta), KeyLocation::Left), 0xffe7);
        assert_eq!(x_keysym(Key::Named(NamedKey::Super), KeyLocation::Right), 0xffec);
        assert_eq!(x_keysym(Key::Named(NamedKey::Enter), KeyLocation::Numpad), 0xff8d);
        assert_eq!(x_keysym(Key::Character("1"), KeyLocation::Numpad), 0xffb1);
        assert_eq!(x_keysym(Key::Named(NamedKey::End), KeyLocation::Numpad), 0xff9c);
        assert_eq!(
            x_keysym(Key::Named(NamedKey::ContextMenu), KeyLocation::Standard),
            0xff67
        );
        assert_eq!(
            x_keysym(Key::Named(NamedKey::Clear), KeyLocation::Standard),
            0xff0b
        );
        assert_eq!(x_keysym(Key::Named(NamedKey::F35), KeyLocation::Standard), 0xffe0);
        assert_eq!(
            x_keysym(
                Key::Unidentified(NativeKey::Xkb(0x1008_ff12)),
                KeyLocation::Standard
            ),
            0x1008_ff12
        );
    }

    #[test]
    fn dead_keys_do_not_insert_their_spacing_accent_before_an_ime_commit() {
        assert_eq!(x_keysym(Key::Dead(Some('´')), KeyLocation::Standard), 0);
        assert_eq!(byte_offset_to_char_index("éλ日", 2), 1);
        assert_eq!(byte_offset_to_char_index("éλ日", 4), 2);
        assert_eq!(byte_offset_to_char_index("éλ日", 7), 3);
    }

    #[test]
    fn retained_native_coordinates_are_reinterpreted_at_the_current_scale() {
        let physical = PhysicalPosition::new(240.0, 180.0);
        assert_eq!(web_logical_position(physical, 1.0), egui::pos2(240.0, 180.0));
        assert_eq!(web_logical_position(physical, 2.0), egui::pos2(120.0, 90.0));
        assert_eq!(web_logical_position(physical, 2.5), egui::pos2(96.0, 72.0));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod web_hardware_keycode_tests {
    use super::*;
    use winit::keyboard::KeyCode;

    #[test]
    fn linux_hardware_keycodes_use_wpe_xkb_numbers_not_evdev_scancodes() {
        assert_eq!(web_hardware_keycode(PhysicalKey::Code(KeyCode::KeyA)), 38);
        assert_eq!(web_hardware_keycode(PhysicalKey::Code(KeyCode::Escape)), 9);
        assert_eq!(web_hardware_keycode(PhysicalKey::Code(KeyCode::ShiftRight)), 62);
        assert_eq!(
            web_hardware_keycode(PhysicalKey::Unidentified(NativeKeyCode::Xkb(300))),
            308
        );
        assert_eq!(
            web_hardware_keycode(PhysicalKey::Unidentified(NativeKeyCode::Unidentified)),
            0
        );
        assert_eq!(
            web_hardware_keycode(PhysicalKey::Unidentified(NativeKeyCode::Xkb(u32::MAX))),
            0
        );
    }
}

#[cfg(test)]
mod web_ime_lifecycle_tests {
    use super::*;

    #[test]
    fn replacing_or_closing_a_web_document_retires_its_uncommitted_composition() {
        let mut ime = NativeImeState::default();
        assert!(ime.set_surface(Some(41)));
        ime.update(&Ime::Preedit("é".to_owned(), Some((2, 2))));
        assert!(ime.composing);
        assert!(!ime.set_surface(Some(41)));
        assert!(
            ime.composing,
            "a repaint of the same document must retain composition"
        );
        assert!(ime.set_surface(Some(42)));
        assert!(
            !ime.composing,
            "the next document must not inherit a marked character"
        );
        ime.update(&Ime::Preedit("λ".to_owned(), Some((2, 2))));
        assert!(ime.set_surface(None));
        assert!(
            !ime.composing,
            "after host Escape, launcher Enter must not remain suppressed"
        );
    }
}

#[cfg(test)]
mod web_scroll_lifecycle_tests {
    use super::*;

    #[test]
    fn native_cursor_left_clears_hover_but_keeps_release_and_scroll_stop_outside() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(100.0, 80.0));
        let mut pointer = WebPointerState::default();
        pointer.set_surface(Some(41));
        pointer.position = Some(rect.center());
        assert!(pointer.motion(rect).is_some());
        assert_eq!(pointer.departure(), Some((-1.0, -1.0)));
        assert_eq!(pointer.position, None);
        assert!(!pointer.hovered);
        assert_eq!(pointer.departure(), None);

        // Native CursorMoved(inside) -> MouseInput(press) -> CursorLeft ->
        // MouseInput(release), with no intermediate outside CursorMoved.
        pointer.position = Some(rect.center());
        assert!(pointer.motion(rect).is_some());
        assert!(pointer.button(rect, 1, true).is_some());
        assert_eq!(pointer.departure(), Some((-1.0, -1.0)));
        assert_eq!(pointer.position, None);
        assert!(pointer.captured(), "CursorLeft must not release the held button");
        assert_eq!(pointer.departure(), None);
        pointer.position = Some(rect.center());
        assert_eq!(
            pointer.button(rect, 1, false),
            Some((-1.0, -1.0)),
            "the release cannot activate the control at the old inside endpoint"
        );
        assert!(!pointer.captured());

        pointer.position = Some(rect.center());
        assert!(pointer.motion(rect).is_some());
        assert!(pointer.scroll_position(rect, TouchPhase::Started).is_some());
        assert_eq!(pointer.departure(), Some((-1.0, -1.0)));
        assert_eq!(pointer.position, None);
        assert!(pointer.scrolling);
        pointer.position = Some(rect.center());
        assert_eq!(
            pointer.scroll_position(rect, TouchPhase::Ended),
            Some((-1.0, -1.0))
        );
        assert!(!pointer.scrolling);
    }

    #[test]
    fn a_document_scroll_keeps_its_final_stop_after_the_pointer_leaves() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(100.0, 80.0));
        let mut pointer = WebPointerState::default();
        pointer.set_surface(Some(41));
        pointer.position = Some(egui::pos2(30.0, 40.0));
        assert_eq!(
            pointer.scroll_position(rect, TouchPhase::Started),
            Some((20.0, 20.0))
        );
        pointer.position = Some(egui::pos2(120.0, 110.0));
        assert_eq!(
            pointer.scroll_position(rect, TouchPhase::Moved),
            Some((110.0, 90.0))
        );
        assert_eq!(
            pointer.scroll_position(rect, TouchPhase::Ended),
            Some((110.0, 90.0))
        );
        assert!(
            pointer.scroll_position(rect, TouchPhase::Moved).is_none(),
            "a later chrome scroll is not captured"
        );
        pointer.position = Some(rect.center());
        assert!(pointer.scroll_position(rect, TouchPhase::Started).is_some());
        pointer.set_surface(Some(42));
        pointer.position = Some(egui::pos2(120.0, 110.0));
        assert!(
            pointer.scroll_position(rect, TouchPhase::Cancelled).is_none(),
            "a replacement cannot inherit the old gesture"
        );
    }
}

#[cfg(test)]
mod preview_admission_tests {
    use super::*;

    #[test]
    fn direct_provider_publication_cannot_reuse_host_preview_admission() {
        let mut state = crate::LauncherViewModel::new();
        state.activate();
        state.apply(UiCommand::SetQuery("preview".into()));
        state.begin_generation(crikey_core::Generation::from_raw(1));
        state.publish(
            crikey_core::Generation::from_raw(1),
            vec![ResultRow {
                target: crate::ActionTarget::Result {
                    owner: crikey_core::PluginId("preview-admission-fixture".into()),
                    item: crikey_core::ItemId("A".into()),
                },
                source: Some(crate::ResultSource {
                    owner: crikey_core::PluginId("preview-admission-fixture".into()),
                    item: crikey_core::ItemId("A".into()),
                    kind: crate::ResultSourceKind::Ordinary,
                }),
                command_state: None,
                label: "A".into(),
                description: String::new(),
                icon_reference: None,
                icon: None,
                category: String::new(),
                plugin_name: String::new(),
                highlights: Vec::new(),
                argument_hint: None,
                status: None,
                default_action: None,
                alternate_actions: Vec::new(),
                deferred_preview: None,
            }],
            false,
        );
        let selection = state.preview_selection().unwrap();
        state.publish_preview(&selection, crate::PreviewStatus::Loading);
        let host = state.frame().unwrap();
        let mut mailbox = FrameMailbox::default();
        record_overlay(&mut mailbox, 1, &host);
        let mut provider = host.clone();
        provider.preview = Default::default();
        // Even equal row IDs and generations do not grant a provider frame the
        // logical view/selection/request admission held only by the host.
        let admitted = with_overlay(&mailbox, 1, &provider);
        assert!(admitted.preview.status.is_none());
        assert!(Arc::ptr_eq(&admitted.rows, &provider.rows));
        provider.generation = crikey_core::Generation::from_raw(2);
        assert!(with_overlay(&mailbox, 1, &provider).preview.status.is_none());
    }
}

#[cfg(test)]
mod popup_keyboard_tests {
    use super::*;
    use crikey_core::structured_view::*;
    use std::num::NonZeroU64;

    #[test]
    fn native_semantic_down_retires_standard_first_click_before_host_refresh() {
        for grid in [false, true] {
            let mut descriptor = (*crate::standard_view::tests::descriptor(2)).clone();
            let StandardView::Grid(mut layout) = descriptor.view else {
                unreachable!()
            };
            layout.columns = 1;
            descriptor.view = if grid {
                StandardView::Grid(layout)
            } else {
                StandardView::List(layout.collection)
            };
            let descriptor = Arc::new(descriptor);
            let owner = descriptor.definitions[0].item.plugin_id.clone();
            let mut model = crate::LauncherViewModel::new();
            model.activate();
            let request = model
                .open_standard_route(
                    owner.clone(),
                    7,
                    StructuredRouteOutcome::Push(RouteId("native-key".into())),
                )
                .unwrap();
            let mut context = ViewExecutionContext {
                route: request.route,
                session: request.session,
                revision: NonZeroU64::new(11).unwrap(),
            };
            assert!(model.publish_standard_view(
                owner.clone(),
                7,
                ViewReply {
                    context: context.clone(),
                    descriptor: descriptor.clone(),
                }
            ));
            let renderer = create_launcher_context();
            let raw = |time, events| egui::RawInput {
                time: Some(time),
                events,
                focused: true,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 640.0),
                )),
                ..Default::default()
            };
            let mut frame = model.frame().unwrap();
            let paint = build_launcher_frame(&renderer, raw(1.0, vec![]), &frame);
            let a = paint
                .output
                .shapes
                .iter()
                .find_map(|shape| {
                    let egui::Shape::Text(text) = &shape.shape else {
                        return None;
                    };
                    (text.galley.text() == "Item 0").then(|| text.pos + egui::vec2(3.0, 3.0))
                })
                .expect("first item painted");
            let click = || {
                vec![
                    egui::Event::PointerMoved(a),
                    egui::Event::PointerButton {
                        pos: a,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: a,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]
            };
            let first = build_launcher_frame(&renderer, raw(1.05, click()), &frame);
            for command in first.commands {
                model.apply(command);
            }
            if let Some(next) = model.frame() {
                frame = next;
            }
            // Exercise the real native translation/semantic-dispatch seam.
            // No raw egui Key is injected: the window path consumes this key.
            let down = prepare_native_key_command(
                &renderer,
                translate_keyboard(
                    Key::Named(NamedKey::ArrowDown),
                    ElementState::Pressed,
                    ModifiersState::empty(),
                    Some(&frame),
                    false,
                    &crate::navigation::CompiledNavigation::default(),
                    navigation_owner(&renderer, Some(&frame)),
                ),
            )
            .expect("native Down translates");
            assert!(matches!(
                model.apply(down),
                Some(crate::UiEffect::RefreshStandard(_))
            ));
            context.revision = NonZeroU64::new(12).unwrap();
            assert!(model.publish_standard_view(owner, 7, ViewReply { context, descriptor }));
            frame = model.frame().unwrap();
            let third = build_launcher_frame(&renderer, raw(1.15, click()), &frame);
            let effects: Vec<_> = third
                .commands
                .into_iter()
                .filter_map(|command| model.apply(command))
                .collect();
            assert!(!effects
                .iter()
                .any(|effect| matches!(effect, crate::UiEffect::ExecuteStandard { .. })));
            assert_eq!(model.standard_host_state().selected.unwrap().item.0, "item-0");
            assert!(model.take_standard_activation().is_none());
        }
    }

    #[test]
    fn native_menu_owns_settings_shortcut_and_escape_before_route_navigation() {
        use crate::standard_view::tests::apply_standard_frame_commands;
        let mut model = crate::LauncherViewModel::new();
        model.activate();
        let descriptor = crate::standard_view::tests::descriptor(6);
        let owner = descriptor.definitions[0].item.plugin_id.clone();
        let request = model
            .open_standard_route(
                owner.clone(),
                7,
                StructuredRouteOutcome::Push(RouteId("grid".into())),
            )
            .unwrap();
        assert!(model.publish_standard_view(
            owner,
            7,
            ViewReply {
                context: ViewExecutionContext {
                    route: request.route,
                    session: request.session,
                    revision: NonZeroU64::new(11).unwrap()
                },
                descriptor,
            }
        ));
        let route_view = model.view().unwrap();
        let route_context = model.standard_surface().unwrap().context.clone();
        let logical = route_context.session.logical_view;
        let renderer = create_launcher_context();
        let frame = model.frame().unwrap();
        let raw = |events| egui::RawInput {
            events,
            focused: true,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(720.0, 640.0),
            )),
            ..Default::default()
        };
        let first = build_launcher_frame(&renderer, raw(vec![]), &frame);
        let position = first
            .output
            .shapes
            .iter()
            .filter_map(|shape| {
                let egui::epaint::Shape::Text(text) = &shape.shape else {
                    return None;
                };
                let center = text.galley.rect.translate(text.pos.to_vec2()).center();
                (text.galley.text() == "Actions" && shape.clip_rect.contains(center)).then_some(center)
            })
            .min_by(|left, right| left.y.total_cmp(&right.y))
            .expect("route actions menu");
        build_launcher_frame(
            &renderer,
            raw(vec![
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
            ]),
            &frame,
        );
        assert!(egui_popup_open(&renderer));
        let command_modifier = if cfg!(target_os = "macos") {
            ModifiersState::SUPER
        } else {
            ModifiersState::CONTROL
        };
        assert!(translate_keyboard(
            Key::Character(","),
            ElementState::Pressed,
            command_modifier,
            Some(&frame),
            egui_popup_open(&renderer),
            &crate::navigation::CompiledNavigation::default(),
            crate::navigation::NavigationOwner::Host,
        )
        .is_none());
        // Native ingress leaves this key with the menu. The egui fallback
        // must not reinterpret the same forwarded event as Open Settings.
        let popup_shortcut = build_launcher_frame(
            &renderer,
            raw(vec![egui::Event::Key {
                key: egui::Key::Comma,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }]),
            &frame,
        );
        apply_standard_frame_commands(&mut model, popup_shortcut.commands);
        assert!(egui_popup_open(&renderer));
        assert_eq!(model.view(), Some(route_view));
        assert_eq!(model.standard_surface().unwrap().context, route_context);
        assert!(translate_keyboard(
            Key::Named(NamedKey::Escape),
            ElementState::Pressed,
            ModifiersState::empty(),
            Some(&frame),
            egui_popup_open(&renderer),
            &crate::navigation::CompiledNavigation::default(),
            crate::navigation::NavigationOwner::Host
        )
        .is_none());
        let closed = build_launcher_frame(
            &renderer,
            raw(vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]),
            &frame,
        );
        assert!(!closed
            .commands
            .iter()
            .any(|command| matches!(command, UiCommand::Cancel | UiCommand::Back)));
        apply_standard_frame_commands(&mut model, closed.commands);
        assert_eq!(model.view(), Some(route_view));
        assert_eq!(model.standard_surface().unwrap().context, route_context);
        // Finish the popup's close/repaint lifetime before the next native key.
        build_launcher_frame(&renderer, raw(vec![]), &frame);
        assert!(
            !egui_popup_open(&renderer),
            "Escape closes the native menu, not its route"
        );
        let right = translate_keyboard(
            Key::Named(NamedKey::ArrowRight),
            ElementState::Pressed,
            ModifiersState::empty(),
            Some(&frame),
            egui_popup_open(&renderer),
            &crate::navigation::CompiledNavigation::default(),
            crate::navigation::NavigationOwner::Host,
        )
        .unwrap();
        model.apply(right);
        assert_eq!(
            model.standard_surface().unwrap().context.session.logical_view,
            logical
        );
        assert_eq!(model.standard_host_state().selected.unwrap().item.0, "item-1");
        let frame = model.frame().unwrap();
        assert!(matches!(
            translate_keyboard(
                Key::Character(","),
                ElementState::Pressed,
                command_modifier,
                Some(&frame),
                egui_popup_open(&renderer),
                &crate::navigation::CompiledNavigation::default(),
                crate::navigation::NavigationOwner::Host,
            ),
            Some(UiCommand::OpenSettings)
        ));
        let settings_shortcut = build_launcher_frame(
            &renderer,
            raw(vec![egui::Event::Key {
                key: egui::Key::Comma,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }]),
            &frame,
        );
        apply_standard_frame_commands(&mut model, settings_shortcut.commands);
        assert_eq!(model.view().unwrap().1, crate::ViewKind::Settings);
    }
    #[test]
    fn actual_form_keeps_text_password_and_ime_ownership_with_remapped_navigation() {
        use crate::navigation::{CompiledNavigation, NavigationStyle};
        use crikey_core::structured_arguments::{
            ArgumentField, ArgumentSchema, ExecutableKey, FieldId, FieldKind, NonSecretValue, OwnedItem,
            StructuredValue,
        };
        use crikey_core::structured_view::{
            ActionMenuEntry, FormView, StandardView, StructuredRouteOutcome, ViewExecutionContext, ViewReply,
        };
        let mut descriptor = (*crate::standard_view::tests::descriptor(1)).clone();
        let owner = descriptor.definitions[0].item.plugin_id.clone();
        let target = OwnedItem {
            owner: owner.clone(),
            item: descriptor.definitions[0].item.stable_id.clone(),
        };
        descriptor.view = StandardView::Form(FormView {
            submit: ExecutableKey { target, action: None },
        });
        let fields = vec![
            ArgumentField {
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
            },
            ArgumentField {
                id: FieldId("password".into()),
                label: "Password".into(),
                required: true,
                placeholder: None,
                validation_message: None,
                kind: FieldKind::Password {
                    min_bytes: 1,
                    max_bytes: 128,
                },
            },
        ];
        let ActionMenuEntry::Action(binding) =
            &mut Arc::make_mut(&mut descriptor.definitions)[0].action_sections[0].entries[0]
        else {
            unreachable!()
        };
        binding.schema = Some(Arc::new(ArgumentSchema { fields }));
        let mut model = crate::LauncherViewModel::new();
        model.activate();
        let request = model
            .open_standard_route(
                owner.clone(),
                7,
                StructuredRouteOutcome::Push(crikey_core::structured_view::RouteId("real-form".into())),
            )
            .unwrap();
        assert!(model.publish_standard_view(
            owner,
            7,
            ViewReply {
                context: ViewExecutionContext {
                    route: request.route,
                    session: request.session,
                    revision: std::num::NonZeroU64::new(11).unwrap()
                },
                descriptor: Arc::new(descriptor),
            }
        ));
        let context = create_launcher_context();
        set_launcher_navigation(
            &context,
            Arc::new(
                CompiledNavigation::compile(
                    NavigationStyle::Default,
                    r#"{"activate":["F8"],"next":["Alt+J"]}"#,
                )
                .unwrap(),
            ),
        );
        let mut editor = crate::typed_input::TypedEditor::default();
        let mut submissions = Vec::new();
        let mut view = model.frame().unwrap();
        fn paint(
            context: &egui::Context,
            editor: &mut crate::typed_input::TypedEditor,
            model: &mut crate::LauncherViewModel,
            view: &mut ViewModel,
            submissions: &mut Vec<crate::TypedInputSubmission>,
            events: Vec<egui::Event>,
        ) -> NativeUiFrame {
            if let Some(current) = model.frame() {
                *view = current;
            }
            let frame = build_launcher_frame_with_transparency(
                context,
                RawInput {
                    focused: true,
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 720.0))),
                    ..Default::default()
                },
                view,
                false,
                false,
                editor,
                submissions,
            );
            assert!(!frame.commands.iter().any(|command| matches!(
                command,
                UiCommand::SetQuery(_)
                    | UiCommand::SelectNext
                    | UiCommand::ExecuteDefault
                    | UiCommand::ActivateSelectedAction
            )));
            for command in &frame.commands {
                model.apply(command.clone());
            }
            frame
        }
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        paint(
            &context,
            &mut editor,
            &mut model,
            &mut view,
            &mut submissions,
            vec![],
        );
        paint(
            &context,
            &mut editor,
            &mut model,
            &mut view,
            &mut submissions,
            vec![],
        );
        paint(
            &context,
            &mut editor,
            &mut model,
            &mut view,
            &mut submissions,
            vec![
                egui::Event::Text("jk".into()),
                key(egui::Key::ArrowLeft, egui::Modifiers::NONE),
                egui::Event::Text("x".into()),
                key(egui::Key::F8, egui::Modifiers::NONE),
                key(
                    egui::Key::J,
                    egui::Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                ),
            ],
        );
        paint(
            &context,
            &mut editor,
            &mut model,
            &mut view,
            &mut submissions,
            vec![
                egui::Event::Ime(egui::ImeEvent::Enabled),
                egui::Event::Ime(egui::ImeEvent::Preedit("字".into())),
            ],
        );
        let name = paint(
            &context,
            &mut editor,
            &mut model,
            &mut view,
            &mut submissions,
            vec![
                egui::Event::Ime(egui::ImeEvent::Commit("字".into())),
                egui::Event::Ime(egui::ImeEvent::Disabled),
            ],
        );
        let password = name
            .output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "Enter password" => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                _ => None,
            })
            .expect("the actual private form control is visible");
        paint(
            &context,
            &mut editor,
            &mut model,
            &mut view,
            &mut submissions,
            vec![
                egui::Event::PointerMoved(password),
                egui::Event::PointerButton {
                    pos: password,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: password,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        paint(
            &context,
            &mut editor,
            &mut model,
            &mut view,
            &mut submissions,
            vec![
                egui::Event::Text("canary".into()),
                key(egui::Key::F8, egui::Modifiers::NONE),
                key(
                    egui::Key::J,
                    egui::Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                ),
            ],
        );
        paint(
            &context,
            &mut editor,
            &mut model,
            &mut view,
            &mut submissions,
            vec![
                egui::Event::Ime(egui::ImeEvent::Enabled),
                egui::Event::Ime(egui::ImeEvent::Preedit("密".into())),
            ],
        );
        paint(
            &context,
            &mut editor,
            &mut model,
            &mut view,
            &mut submissions,
            vec![
                egui::Event::Ime(egui::ImeEvent::Commit("密".into())),
                egui::Event::Ime(egui::ImeEvent::Disabled),
            ],
        );
        assert!(
            submissions.is_empty(),
            "host remaps cannot submit editor-owned fields"
        );
        paint(
            &context,
            &mut editor,
            &mut model,
            &mut view,
            &mut submissions,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert_eq!(submissions.len(), 1);
        let submitted = submissions.pop().unwrap();
        assert!(matches!(submitted.values.0.get(&FieldId("name".into())),
            Some(StructuredValue::NonSecret(NonSecretValue::Text(name))) if name == "jx字k"));
        assert!(matches!(submitted.values.0.get(&FieldId("password".into())),
            Some(StructuredValue::Password(password)) if password.expose_plaintext() == "canary密"));
        assert!(model.query.is_empty());
    }
    #[test]
    fn compact_root_budgets_two_bounded_diagnostics_without_losing_footer_at_any_size_or_dpi() {
        use crate::appearance::{AppearanceCache, AppearancePreferences, InterfaceSize, SystemTheme};
        for size in [InterfaceSize::Small, InterfaceSize::Default, InterfaceSize::Large] {
            for dpi in [1.0, 2.0] {
                let appearance = AppearanceCache::new(
                    AppearancePreferences {
                        interface_size: size,
                        ..Default::default()
                    },
                    SystemTheme::Dark,
                )
                .unwrap();
                let metrics = appearance.resolved().metrics();
                let mut model = crate::LauncherViewModel::new();
                model.activate();
                let initial = model.frame().unwrap();
                let expanded = metrics.default_window_height.ceil() as u32;
                assert_eq!(
                    desired_window_height(&initial, expanded, metrics),
                    metrics.compact_window_height.ceil() as u32
                );
                let preferences = "Invalid desired preference; last-good appearance retained. ".repeat(20);
                let shortcuts =
                    "An actually-held shortcut is unavailable; other bindings remain active. ".repeat(20);
                model.set_interface_diagnostic(
                    crate::InterfaceDiagnosticSource::Preferences,
                    Some(preferences.clone()),
                );
                model.set_interface_diagnostic(
                    crate::InterfaceDiagnosticSource::Shortcuts,
                    Some(shortcuts.clone()),
                );
                let view = model.frame().unwrap();
                let height = desired_window_height(&view, expanded, metrics);
                assert_eq!(
                    height,
                    (metrics.compact_window_height + 2.0 * (metrics.control_height + metrics.item_spacing_y))
                        .ceil() as u32
                );
                let context = create_launcher_context();
                set_launcher_appearance(&context, appearance.resolved());
                let draw = |events| {
                    let mut input = RawInput {
                        focused: true,
                        events,
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            vec2(480.0, height as f32),
                        )),
                        ..Default::default()
                    };
                    input
                        .viewports
                        .entry(egui::ViewportId::ROOT)
                        .or_default()
                        .native_pixels_per_point = Some(dpi);
                    build_launcher_frame(&context, input, &view)
                };
                draw(vec![]);
                let frame = draw(vec![]);
                let mut settings = None;
                for label in [preferences.as_str(), shortcuts.as_str(), "Settings"] {
                    let (shape, text) = frame
                        .output
                        .shapes
                        .iter()
                        .find_map(|shape| match &shape.shape {
                            egui::Shape::Text(text) if text.galley.text() == label => Some((shape, text)),
                            _ => None,
                        })
                        .unwrap_or_else(|| {
                            panic!("the bounded diagnostic/footer control is painted: {label}")
                        });
                    let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                    assert!(
                        shape.clip_rect.contains_rect(rect),
                        "{size:?} {dpi}x text={label:?} rect={rect:?} clip={:?}",
                        shape.clip_rect
                    );
                    assert!(rect.left() >= 0.0 && rect.right() <= 480.0 && rect.bottom() <= height as f32);
                    assert_eq!(text.galley.rows.len(), 1);
                    if label == "Settings" {
                        settings = Some(rect.center());
                    } else {
                        assert!(text.galley.elided);
                    }
                }
                let position = settings.unwrap();
                let clicked = draw(vec![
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
                ]);
                assert!(
                    clicked.commands.contains(&UiCommand::OpenSettings),
                    "{size:?} {dpi}x: {:?}",
                    clicked.commands
                );
            }
        }
    }

    #[test]
    fn native_preview_document_keys_bypass_remapped_host_actions() {
        use crate::navigation::{CompiledNavigation, NavigationAction, NavigationStyle};
        let navigation = Arc::new(CompiledNavigation::compile(
            NavigationStyle::Default,
            r#"{"toggle-preview":["PageDown","F8"],"page-down":[],"cancel":["Tab","Escape"],"complete":[]}"#,
        ).unwrap());
        let mut model = crate::LauncherViewModel::new();
        model.activate();
        let mut view = model.frame().unwrap();
        view.preview.status = Some(crate::PreviewStatus::Loading);
        view.preview.focused = true;
        let context = create_launcher_context();
        set_launcher_navigation(&context, navigation.clone());
        let raw = || RawInput {
            focused: true,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 520.0))),
            ..Default::default()
        };
        build_launcher_frame(&context, raw(), &view);
        build_launcher_frame(&context, raw(), &view);
        let owner = navigation_owner(&context, Some(&view));
        let route = navigation_context(&view, owner, false);
        for (key, action) in [
            (NamedKey::PageDown, NavigationAction::TogglePreview),
            (NamedKey::Tab, NavigationAction::Cancel),
        ] {
            assert!(translate_keyboard(
                Key::Named(key),
                ElementState::Pressed,
                ModifiersState::empty(),
                Some(&view),
                false,
                &navigation,
                owner,
            )
            .is_none());
            let reserved = if action == NavigationAction::Cancel {
                "Tab"
            } else {
                "PageDown"
            };
            assert!(!navigation.hints(action, route).any(|hint| hint == reserved));
        }
        for key in [NamedKey::Escape, NamedKey::F8] {
            assert_eq!(
                translate_keyboard(
                    Key::Named(key),
                    ElementState::Pressed,
                    ModifiersState::empty(),
                    Some(&view),
                    false,
                    &navigation,
                    owner,
                ),
                Some(UiCommand::LeavePreview)
            );
        }
    }
}
