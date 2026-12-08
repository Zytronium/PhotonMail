use std::{
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    thread,
    time::Instant,
};

use atomic_refcell::AtomicRefCell;
use blitz_dom::{
    Document, DocumentConfig, DocumentMutator, LocalName, Namespace, QualName, StyleThreading,
    local_name,
    node::{ImageData, RasterImageData},
};
use blitz_html::HtmlDocument;
use blitz_paint::paint_scene;
use blitz_traits::{
    events::{
        BlitzKeyEvent, BlitzPointerEvent, BlitzPointerId, BlitzWheelDelta, BlitzWheelEvent,
        KeyState, MouseEventButton, MouseEventButtons, Point, PointerCoords, PointerDetails,
        UiEvent,
    },
    navigation::NavigationProvider,
    net::NetProvider,
    shell::{ColorScheme, ShellProvider, Viewport},
};
use freya_core::prelude::{
    Bytes, Code as FreyaCode, Force, Key as FreyaKey, Modifiers as FreyaModifiers,
    MouseButton as FreyaMouseButton, TouchEventData, TouchPhase,
};
use freya_engine::prelude::{Canvas, Matrix, Picture, PictureRecorder, Rect};
use futures_channel::mpsc::UnboundedSender;
use keyboard_types::{
    Code as BlitzCode, Key as BlitzKey, Location as BlitzLocation, Modifiers as BlitzModifiers,
};
use smol_str::SmolStr;

use crate::{
    anyrender::{SkiaSceneCache, SkiaScenePainter},
    cache::ResourceCache,
    fonts::font_context,
    handle::{AnchorRect, ElementHit},
    net::{
        FetchRequest, FreyaNavigationProvider, FreyaShellProvider, GifAnimationContext,
        GifFrameUpdate, HttpNetProvider,
    },
};

type WorkerTask = Box<dyn FnOnce(&mut BlitzDocumentState) + Send>;

enum WorkerCommand {
    Task(WorkerTask),
    Paint {
        width: u32,
        height: u32,
        scale: f32,
    },
    GifFrame,
    ElementsAt {
        x: f32,
        y: f32,
        response: Sender<Vec<ElementHit>>,
    },
}

/// A non-blocking UI handle for a document rendered on its own thread.
pub(crate) struct BlitzState {
    commands: Sender<WorkerCommand>,
    picture: Arc<Mutex<Option<Picture>>>,
    cursor: Arc<Mutex<Option<cursor_icon::CursorIcon>>>,
    cursor_updates: UnboundedSender<Option<cursor_icon::CursorIcon>>,
    redraw: Arc<AtomicBool>,
    paint_pending: Arc<AtomicBool>,
    wake: UnboundedSender<()>,
    paint_key: Option<(u32, u32, u32)>,
}

impl BlitzState {
    pub fn new(
        wake: UnboundedSender<()>,
        clipboard: UnboundedSender<String>,
        navigate: UnboundedSender<String>,
        fetch: UnboundedSender<FetchRequest>,
        resource_cache: ResourceCache,
        fonts: Vec<Bytes>,
        anchor_id: Option<String>,
        anchor_tx: UnboundedSender<Option<AnchorRect>>,
        cursor_updates: UnboundedSender<Option<cursor_icon::CursorIcon>>,
    ) -> Self {
        let font_context = font_context(&fonts);
        let (command_tx, command_rx) = mpsc::channel();
        let gif_frame_commands = command_tx.clone();
        let gif_animations = GifAnimationContext::new(move || {
            gif_frame_commands.send(WorkerCommand::GifFrame).is_ok()
        });
        let picture = Arc::new(Mutex::new(None));
        let cursor = Arc::new(Mutex::new(None));
        let redraw = Arc::new(AtomicBool::new(true));
        let paint_pending = Arc::new(AtomicBool::new(false));
        let worker_picture = picture.clone();
        let worker_redraw = redraw.clone();
        let worker_paint_pending = paint_pending.clone();
        let worker_wake = wake.clone();
        let worker_clipboard = clipboard.clone();
        let worker_gif_animations = gif_animations.clone();

        if let Err(error) = thread::Builder::new()
            .name("html-document-renderer".to_string())
            .spawn(move || {
                let mut document = BlitzDocumentState::new(
                    worker_wake.clone(),
                    worker_clipboard,
                    navigate,
                    fetch,
                    resource_cache,
                    font_context,
                    anchor_id,
                    anchor_tx,
                    worker_redraw,
                    worker_gif_animations,
                );
                let mut last_paint = None;

                while let Ok(command) = command_rx.recv() {
                    match command {
                        WorkerCommand::Task(task) => task(&mut document),
                        WorkerCommand::Paint {
                            width,
                            height,
                            scale,
                        } => {
                            last_paint = Some((width, height, scale));
                            if let Some(picture) = document.render(width, height, scale) {
                                *worker_picture.lock().unwrap() = Some(picture);
                            }
                            worker_paint_pending.store(false, Ordering::Release);
                            let _ = worker_wake.unbounded_send(());
                        }
                        WorkerCommand::GifFrame => {
                            if document.apply_pending_gif_frames()
                                && let Some((width, height, scale)) = last_paint
                            {
                                if let Some(picture) = document.render(width, height, scale) {
                                    *worker_picture.lock().unwrap() = Some(picture);
                                }
                                let _ = worker_wake.unbounded_send(());
                            }
                        }
                        WorkerCommand::ElementsAt { x, y, response } => {
                            let _ = response.send(document.elements_at(x, y));
                        }
                    }
                }
            })
        {
            tracing::error!("Failed to start HTML document renderer: {error}");
        }

        Self {
            commands: command_tx,
            picture,
            cursor,
            cursor_updates,
            redraw,
            paint_pending,
            wake,
            paint_key: None,
        }
    }

    pub fn load(&mut self, html: &str, base_url: Option<String>) {
        *self.picture.lock().unwrap() = None;
        self.paint_key = None;
        self.redraw.store(true, Ordering::Relaxed);
        let _ = self.wake.unbounded_send(());
        let html = html.to_owned();
        self.send(move |state| state.load(&html, base_url));
    }

    pub fn allow_remote_content(&mut self, allow_remote_images: bool, allow_tracking_pixels: bool) {
        self.send(move |state| {
            state.allow_remote_content(allow_remote_images, allow_tracking_pixels)
        });
    }

    pub fn paint(&mut self, canvas: &Canvas, x: f32, y: f32, width: u32, height: u32, scale: f32) {
        if width == 0 || height == 0 {
            return;
        }

        let key = (width, height, scale.to_bits());
        let redraw_requested = self.redraw.swap(false, Ordering::AcqRel);
        if redraw_requested || self.paint_key != Some(key) || self.picture.lock().unwrap().is_none()
        {
            if self
                .paint_pending
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.paint_key = Some(key);
                if self
                    .commands
                    .send(WorkerCommand::Paint {
                        width,
                        height,
                        scale,
                    })
                    .is_err()
                {
                    self.paint_pending.store(false, Ordering::Release);
                }
            } else if redraw_requested {
                self.redraw.store(true, Ordering::Release);
            }
        }

        if let Some(picture) = self.picture.lock().unwrap().as_ref() {
            canvas.draw_picture(picture, Some(&Matrix::translate((x, y))), None);
        }
    }

    pub fn mouse_move(&mut self, x: f32, y: f32) {
        let cursor = self.cursor.clone();
        let cursor_updates = self.cursor_updates.clone();
        self.send(move |state| {
            state.mouse_move(x, y);
            let current = state.get_cursor();
            *cursor.lock().unwrap() = current;
            let _ = cursor_updates.unbounded_send(current);
        });
    }

    pub fn mouse_button(
        &mut self,
        x: f32,
        y: f32,
        button: Option<FreyaMouseButton>,
        pressed: bool,
    ) {
        self.send(move |state| state.mouse_button(x, y, button, pressed));
    }

    pub fn touch(&mut self, data: &TouchEventData, phase: TouchPhase) {
        let input = TouchInput {
            id: BlitzPointerId::Finger(data.finger_id),
            x: data.element_location.x as f32,
            y: data.element_location.y as f32,
            screen_x: data.global_location.x as f32,
            screen_y: data.global_location.y as f32,
            pressure: match data.force {
                Some(Force::Normalized(force)) => force,
                Some(Force::Calibrated {
                    force,
                    max_possible_force,
                    ..
                }) if max_possible_force > 0.0 => force / max_possible_force,
                _ => 0.5,
            }
            .clamp(0.0, 1.0),
        };
        self.send(move |state| state.touch(input, phase));
    }

    pub fn wheel(&mut self, x: f32, y: f32, delta_x: f64, delta_y: f64) {
        self.send(move |state| state.wheel(x, y, delta_x, delta_y));
    }

    pub fn key(
        &mut self,
        key: &FreyaKey,
        code: &FreyaCode,
        modifiers: FreyaModifiers,
        pressed: bool,
    ) {
        let event = BlitzKeyEvent {
            key: convert_key(key),
            code: convert_code(code),
            modifiers: convert_modifiers(modifiers),
            location: BlitzLocation::Standard,
            is_auto_repeating: false,
            is_composing: false,
            state: if pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            },
            text: key_text(key),
        };
        self.send(move |state| {
            state.dispatch(if pressed {
                UiEvent::KeyDown(event)
            } else {
                UiEvent::KeyUp(event)
            });
            state.shell_provider.request_redraw();
        });
    }

    pub fn elements_at(&self, x: f32, y: f32) -> Vec<ElementHit> {
        let (response, result) = mpsc::channel();
        if self
            .commands
            .send(WorkerCommand::ElementsAt { x, y, response })
            .is_ok()
        {
            result.recv().unwrap_or_default()
        } else {
            Vec::new()
        }
    }

    pub fn get_cursor(&self) -> Option<cursor_icon::CursorIcon> {
        *self.cursor.lock().unwrap()
    }

    fn send(&self, task: impl FnOnce(&mut BlitzDocumentState) + Send + 'static) {
        let _ = self.commands.send(WorkerCommand::Task(Box::new(task)));
    }
}

struct TouchInput {
    id: BlitzPointerId,
    x: f32,
    y: f32,
    screen_x: f32,
    screen_y: f32,
    pressure: f64,
}

/// Owns a parsed Blitz document and paints it on its dedicated renderer thread.
struct BlitzDocumentState {
    document: Option<HtmlDocument>,
    font_context: blitz_dom::FontContext,
    net_provider: Arc<dyn NetProvider>,
    gif_animations: Arc<GifAnimationContext>,
    shell_provider: Arc<dyn ShellProvider>,
    navigation_provider: Arc<dyn NavigationProvider>,
    cache: SkiaSceneCache,
    /// Draw commands replayed on unchanged frames.
    picture: Option<Picture>,
    paint_key: Option<(u32, u32, u32)>,
    buttons: MouseEventButtons,
    active_pointers: Arc<AtomicRefCell<Vec<BlitzPointerEvent>>>,
    created: Instant,
    /// `id` of the element whose position is reported through `anchor_tx`.
    anchor_id: Option<String>,
    anchor_tx: UnboundedSender<Option<AnchorRect>>,
    last_anchor: Option<AnchorRect>,
    allow_remote_images: bool,
    allow_tracking_pixels: bool,
}

impl BlitzDocumentState {
    pub fn new(
        wake: UnboundedSender<()>,
        clipboard: UnboundedSender<String>,
        navigate: UnboundedSender<String>,
        fetch: UnboundedSender<FetchRequest>,
        resource_cache: ResourceCache,
        font_context: blitz_dom::FontContext,
        anchor_id: Option<String>,
        anchor_tx: UnboundedSender<Option<AnchorRect>>,
        redraw: Arc<AtomicBool>,
        gif_animations: Arc<GifAnimationContext>,
    ) -> Self {
        let shell_provider: Arc<dyn ShellProvider> = Arc::new(FreyaShellProvider {
            redraw: redraw.clone(),
            wake,
            clipboard,
        });
        Self {
            document: None,
            font_context,
            net_provider: Arc::new(HttpNetProvider {
                fetch,
                cache: resource_cache,
                gif_animations: gif_animations.clone(),
            }),
            gif_animations,
            shell_provider,
            navigation_provider: Arc::new(FreyaNavigationProvider { navigate }),
            cache: SkiaSceneCache::new(),
            picture: None,
            paint_key: None,
            buttons: MouseEventButtons::empty(),
            active_pointers: Arc::new(AtomicRefCell::new(Vec::new())),
            created: Instant::now(),
            anchor_id,
            anchor_tx,
            last_anchor: None,
            allow_remote_images: false,
            allow_tracking_pixels: false,
        }
    }

    pub fn load(&mut self, html: &str, base_url: Option<String>) {
        self.gif_animations.start_document();
        let config = DocumentConfig {
            base_url,
            net_provider: Some(self.net_provider.clone()),
            shell_provider: Some(self.shell_provider.clone()),
            navigation_provider: Some(self.navigation_provider.clone()),
            font_ctx: Some(self.font_context.clone()),
            style_threading: StyleThreading::Parallel,
            ..Default::default()
        };
        self.document = Some(HtmlDocument::from_html(html, config));
        self.apply_remote_content_policy();
        self.active_pointers.borrow_mut().clear();
        self.paint_key = None;
        self.last_anchor = None;
        self.shell_provider.request_redraw();
    }

    fn apply_pending_gif_frames(&mut self) -> bool {
        if let Some(frame) = self.gif_animations.take_latest_frame() {
            if frame.generation == self.gif_animations.generation() {
                self.apply_gif_frame(frame);
                return true;
            }
        }
        false
    }

    fn apply_gif_frame(&mut self, frame: GifFrameUpdate) {
        let Some(document) = self.document.as_mut() else {
            return;
        };
        let matching_images = document
            .tree()
            .iter()
            .filter_map(|(node_id, node)| {
                let element = node.data.downcast_element()?;
                (element.name.local == local_name!("img")
                    && element.attr(local_name!("src")) == Some(frame.url.as_str()))
                .then_some(node_id)
            })
            .collect::<Vec<_>>();
        if matching_images.is_empty() {
            return;
        }

        let mut inner = document.inner_mut();
        for node_id in matching_images {
            if let Some(image_data) = inner
                .get_node_mut(node_id)
                .and_then(|node| node.data.downcast_element_mut())
                .and_then(|element| element.image_data_mut())
            {
                *image_data = ImageData::Raster(RasterImageData::new(
                    frame.width,
                    frame.height,
                    frame.pixels.clone(),
                ));
            }
        }
    }

    pub fn allow_remote_content(&mut self, allow_remote_images: bool, allow_tracking_pixels: bool) {
        if self.allow_remote_images == allow_remote_images
            && self.allow_tracking_pixels == allow_tracking_pixels
        {
            return;
        }
        self.allow_remote_images = allow_remote_images;
        self.allow_tracking_pixels = allow_tracking_pixels;
        self.apply_remote_content_policy();
    }

    fn apply_remote_content_policy(&mut self) {
        if !self.allow_remote_images && !self.allow_tracking_pixels {
            return;
        }
        let Some(document) = self.document.as_mut() else {
            return;
        };
        let no_namespace = Namespace::from("");
        let remote_src_name = QualName::new(
            None,
            no_namespace.clone(),
            LocalName::from("data-photon-remote-src"),
        );
        let tracking_name = QualName::new(
            None,
            no_namespace.clone(),
            LocalName::from("data-photon-tracking"),
        );
        let src_name = QualName::new(None, no_namespace, local_name!("src"));
        let updates = document
            .tree()
            .iter()
            .filter_map(|(node_id, node)| {
                let element = node.data.downcast_element()?;
                if element.name.local != local_name!("img") {
                    return None;
                }
                let source = element
                    .attrs
                    .iter()
                    .find(|attribute| attribute.name == remote_src_name)?
                    .value
                    .clone();
                let is_tracking_pixel = element
                    .attrs
                    .iter()
                    .any(|attribute| attribute.name == tracking_name && attribute.value == "true");
                ((is_tracking_pixel && self.allow_tracking_pixels)
                    || (!is_tracking_pixel && self.allow_remote_images))
                    .then_some((node_id, source, is_tracking_pixel))
            })
            .collect::<Vec<_>>();
        if updates.is_empty() {
            return;
        }

        let mut inner = document.inner_mut();
        let mut mutator = DocumentMutator::new(&mut inner);
        for (node_id, source, is_tracking_pixel) in updates {
            mutator.set_attribute(node_id, src_name.clone(), &source);
            mutator.clear_attribute(node_id, remote_src_name.clone());
            if is_tracking_pixel {
                mutator.clear_attribute(node_id, tracking_name.clone());
            }
        }
    }

    /// Resolve and record a document frame on the renderer thread.
    pub fn render(&mut self, width: u32, height: u32, scale: f32) -> Option<Picture> {
        self.apply_pending_gif_frames();
        let Some(document) = self.document.as_mut() else {
            return None;
        };
        if width == 0 || height == 0 {
            return None;
        }

        let key = (width, height, scale.to_bits());

        if self.paint_key != Some(key) {
            document.set_viewport(Viewport::new(width, height, scale, ColorScheme::Light));
        }
        document.resolve(self.created.elapsed().as_secs_f64());

        // Report where the tracked element is (relative to this view, scroll applied),
        // or None when it is missing or entirely scrolled out of view.
        if let Some(id) = self.anchor_id.as_deref() {
            let view_height = height as f32 / scale;
            let rect = document.get_element_by_id(id).and_then(|node_id| {
                let node = document.get_node(node_id)?;
                let position = node.absolute_position(0.0, 0.0);
                let size = node.final_layout().size;
                let scroll = document.viewport_scroll();
                let rect = AnchorRect {
                    x: position.x,
                    y: position.y - scroll.y as f32,
                    width: size.width,
                    height: size.height,
                };
                (rect.y + rect.height > 0.0 && rect.y < view_height).then_some(rect)
            });
            if rect != self.last_anchor {
                self.last_anchor = rect;
                let _ = self.anchor_tx.unbounded_send(rect);
            }
        }

        if document.is_animating() {
            self.shell_provider.request_redraw();
        }

        let bounds = Rect::new(0.0, 0.0, width as f32, height as f32);
        let mut recorder = PictureRecorder::new();
        {
            let recording = recorder.begin_recording(bounds, false);
            let mut painter = SkiaScenePainter::new(recording, &mut self.cache);
            paint_scene(&mut painter, document, scale as f64, width, height, 0, 0);
        }
        self.cache.next_gen();

        self.picture = recorder.finish_recording_as_picture(None);
        self.paint_key = Some(key);
        self.picture.clone()
    }

    pub fn mouse_move(&mut self, x: f32, y: f32) {
        let event = self.pointer_event(x, y, MouseEventButton::Main);
        self.dispatch(UiEvent::PointerMove(event));
    }

    pub fn elements_at(&mut self, x: f32, y: f32) -> Vec<ElementHit> {
        let Some(document) = self.document.as_mut() else {
            return Vec::new();
        };
        document.resolve(self.created.elapsed().as_secs_f64());
        document
            .elements_from_point(x, y)
            .iter()
            .filter_map(|node_id| {
                let node = document.get_node(*node_id)?;
                let element = node.data.downcast_element()?;
                Some(ElementHit {
                    tag: element.name.local.to_string(),
                    attributes: element
                        .attrs
                        .iter()
                        .map(|attr| (attr.name.local.to_string(), attr.value.clone()))
                        .collect(),
                })
            })
            .collect()
    }

    pub fn mouse_button(
        &mut self,
        x: f32,
        y: f32,
        button: Option<FreyaMouseButton>,
        pressed: bool,
    ) {
        let button = map_button(button);
        if pressed {
            self.buttons |= MouseEventButtons::from(button);
        } else {
            self.buttons -= MouseEventButtons::from(button);
        }
        let event = self.pointer_event(x, y, button);
        self.dispatch(if pressed {
            UiEvent::PointerDown(event)
        } else {
            UiEvent::PointerUp(event)
        });
        self.shell_provider.request_redraw();
    }

    pub fn touch(&mut self, data: TouchInput, phase: TouchPhase) {
        let id = data.id;
        let pressed = matches!(phase, TouchPhase::Started | TouchPhase::Moved);
        let mut event = self.pointer_event(data.x, data.y, MouseEventButton::Main);
        event.id = id;
        event.coords.screen_x = data.screen_x;
        event.coords.screen_y = data.screen_y;
        event.buttons = if pressed {
            MouseEventButtons::from(MouseEventButton::Main)
        } else {
            MouseEventButtons::empty()
        };
        event.details.pressure = if pressed { data.pressure } else { 0.0 };
        {
            let mut pointers = self.active_pointers.borrow_mut();
            let position = pointers.iter().position(|pointer| pointer.id == id);
            event.is_primary = position
                .map(|position| pointers[position].is_primary)
                .unwrap_or(pointers.is_empty() && phase == TouchPhase::Started);
            if pressed {
                let mut snapshot = event.clone();
                snapshot.active_pointers = Arc::new(AtomicRefCell::new(Vec::new()));
                if let Some(position) = position {
                    pointers[position] = snapshot;
                } else {
                    pointers.push(snapshot);
                }
            } else if let Some(position) = position {
                pointers.remove(position);
            }
        }
        self.dispatch(match phase {
            TouchPhase::Started => UiEvent::PointerDown(event),
            TouchPhase::Moved => UiEvent::PointerMove(event),
            TouchPhase::Ended => UiEvent::PointerUp(event),
            TouchPhase::Cancelled => UiEvent::PointerCancel(event),
        });
        self.shell_provider.request_redraw();
    }

    pub fn wheel(&mut self, x: f32, y: f32, delta_x: f64, delta_y: f64) {
        let coords = self.coords(x, y);
        self.dispatch(UiEvent::Wheel(BlitzWheelEvent {
            delta: BlitzWheelDelta::Pixels(delta_x, delta_y),
            element: Point {
                x: coords.client_x,
                y: coords.client_y,
            },
            coords,
            buttons: self.buttons,
            mods: BlitzModifiers::empty(),
        }));
    }

    fn coords(&self, x: f32, y: f32) -> PointerCoords {
        let (scroll_x, scroll_y) = self
            .document
            .as_ref()
            .map(|document| {
                let scroll = document.viewport_scroll();
                (scroll.x as f32, scroll.y as f32)
            })
            .unwrap_or((0.0, 0.0));
        PointerCoords {
            screen_x: x,
            screen_y: y,
            client_x: x,
            client_y: y,
            page_x: x + scroll_x,
            page_y: y + scroll_y,
        }
    }

    fn pointer_event(&self, x: f32, y: f32, button: MouseEventButton) -> BlitzPointerEvent {
        let coords = self.coords(x, y);
        BlitzPointerEvent {
            id: BlitzPointerId::Mouse,
            is_primary: true,
            element: Point {
                x: coords.client_x,
                y: coords.client_y,
            },
            coords,
            button,
            buttons: self.buttons,
            mods: BlitzModifiers::empty(),
            details: PointerDetails::default(),
            active_pointers: self.active_pointers.clone(),
        }
    }

    fn dispatch(&mut self, event: UiEvent) {
        if let Some(document) = &mut self.document {
            document.handle_ui_event(event);
        }
    }

    /// Get the current cursor icon from the HTML document based on the
    /// last mouse position and CSS cursor rules.
    pub fn get_cursor(&self) -> Option<cursor_icon::CursorIcon> {
        self.document.as_ref().and_then(|doc| doc.get_cursor())
    }
}

impl Drop for BlitzDocumentState {
    fn drop(&mut self) {
        self.gif_animations.start_document();
    }
}

fn map_button(button: Option<FreyaMouseButton>) -> MouseEventButton {
    match button {
        Some(FreyaMouseButton::Right) => MouseEventButton::Secondary,
        Some(FreyaMouseButton::Middle) => MouseEventButton::Auxiliary,
        Some(FreyaMouseButton::Back) => MouseEventButton::Fourth,
        Some(FreyaMouseButton::Forward) => MouseEventButton::Fifth,
        _ => MouseEventButton::Main,
    }
}

fn convert_modifiers(modifiers: FreyaModifiers) -> BlitzModifiers {
    let mut out = BlitzModifiers::empty();
    if modifiers.contains(FreyaModifiers::CONTROL) {
        out |= BlitzModifiers::CONTROL;
    }
    if modifiers.contains(FreyaModifiers::SHIFT) {
        out |= BlitzModifiers::SHIFT;
    }
    if modifiers.contains(FreyaModifiers::ALT) {
        out |= BlitzModifiers::ALT;
    }
    if modifiers.contains(FreyaModifiers::META) {
        out |= BlitzModifiers::META;
    }
    out
}

fn convert_key(key: &FreyaKey) -> BlitzKey {
    BlitzKey::from_str(&key.to_string()).unwrap_or(BlitzKey::Unidentified)
}

fn convert_code(code: &FreyaCode) -> BlitzCode {
    BlitzCode::from_str(&code.to_string()).unwrap_or(BlitzCode::Unidentified)
}

fn key_text(key: &FreyaKey) -> Option<SmolStr> {
    match key {
        FreyaKey::Character(text) => Some(SmolStr::new(text)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, thread, time::Duration};

    use super::*;
    use blitz_dom::node::SpecialElementData;
    use futures_channel::mpsc::unbounded;

    fn image_attributes(
        state: &BlitzDocumentState,
    ) -> Vec<(Option<String>, Option<String>, Option<String>)> {
        let document = state.document.as_ref().unwrap();
        document
            .tree()
            .iter()
            .filter_map(|(_, node)| {
                let element = node.data.downcast_element()?;
                (element.name.local == local_name!("img")).then(|| {
                    let attribute = |name: &str| {
                        element
                            .attrs
                            .iter()
                            .find(|attribute| attribute.name.local.to_string() == name)
                            .map(|attribute| attribute.value.clone())
                    };
                    (
                        attribute("src"),
                        attribute("data-photon-remote-src"),
                        attribute("data-photon-tracking"),
                    )
                })
            })
            .collect()
    }

    #[test]
    fn remote_content_policy_loads_only_consented_images_and_survives_reload() {
        let (wake, _) = unbounded();
        let (clipboard, _) = unbounded();
        let (navigate, _) = unbounded();
        let (fetch, _) = unbounded();
        let (anchor_tx, _) = unbounded();
        let mut state = BlitzDocumentState::new(
            wake,
            clipboard,
            navigate,
            fetch,
            ResourceCache::default(),
            font_context(&[]),
            None,
            anchor_tx,
            Arc::new(AtomicBool::new(true)),
            GifAnimationContext::new(|| true),
        );
        let html = concat!(
            "<img data-photon-remote-src='https://cdn.example.test/banner.png'>",
            "<img data-photon-remote-src='https://tracker.example/pixel' data-photon-tracking='true'>",
        );

        state.load(html, None);
        state.allow_remote_content(false, true);
        let images = image_attributes(&state);
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].0, None);
        assert_eq!(
            images[0].1.as_deref(),
            Some("https://cdn.example.test/banner.png")
        );
        assert_eq!(
            images[1].0.as_deref(),
            Some("https://tracker.example/pixel")
        );
        assert_eq!(images[1].1, None);
        assert_eq!(images[1].2, None);

        state.allow_remote_content(true, true);
        let images = image_attributes(&state);
        assert_eq!(
            images[0].0.as_deref(),
            Some("https://cdn.example.test/banner.png")
        );
        assert_eq!(images[0].1, None);

        state.load(html, None);
        let images = image_attributes(&state);
        assert_eq!(
            images[0].0.as_deref(),
            Some("https://cdn.example.test/banner.png")
        );
        assert_eq!(
            images[1].0.as_deref(),
            Some("https://tracker.example/pixel")
        );
    }

    #[test]
    fn gif_frames_update_only_images_with_the_matching_source() {
        let (wake, _) = unbounded();
        let (clipboard, _) = unbounded();
        let (navigate, _) = unbounded();
        let (fetch, _) = unbounded();
        let (anchor_tx, _) = unbounded();
        let mut state = BlitzDocumentState::new(
            wake,
            clipboard,
            navigate,
            fetch,
            ResourceCache::default(),
            font_context(&[]),
            None,
            anchor_tx,
            Arc::new(AtomicBool::new(true)),
            GifAnimationContext::new(|| true),
        );
        let url = "https://cdn.example.test/animated.gif";
        state.load(
            &format!("<img src='{url}'><img data-photon-remote-src='{url}'>"),
            None,
        );

        let image_id = state
            .document
            .as_ref()
            .unwrap()
            .tree()
            .iter()
            .find_map(|(node_id, node)| {
                let element = node.data.downcast_element()?;
                (element.name.local == local_name!("img")
                    && element.attr(local_name!("src")) == Some(url))
                .then_some(node_id)
            })
            .unwrap();
        let mut document = state.document.as_mut().unwrap().inner_mut();
        let element = document
            .get_node_mut(image_id)
            .unwrap()
            .data
            .downcast_element_mut()
            .unwrap();
        element.special_data = SpecialElementData::Image(Box::new(ImageData::Raster(
            RasterImageData::new(1, 1, Arc::new(vec![0; 4])),
        )));
        drop(document);

        state.apply_gif_frame(GifFrameUpdate {
            url: url.to_string(),
            generation: state.gif_animations.generation(),
            width: 2,
            height: 1,
            pixels: Arc::new(vec![255; 8]),
        });

        let rendered_size = state
            .document
            .as_ref()
            .unwrap()
            .tree()
            .iter()
            .find_map(|(_, node)| {
                let element = node.data.downcast_element()?;
                (element.attr(local_name!("src")) == Some(url))
                    .then(|| {
                        element
                            .raster_image_data()
                            .map(|data| (data.width, data.height))
                    })
                    .flatten()
            });
        assert_eq!(rendered_size, Some((2, 1)));
        assert_eq!(image_attributes(&state)[1].0, None);
    }

    #[test]
    fn loading_a_document_does_not_wait_for_renderer_work() {
        let (wake, _) = unbounded();
        let (clipboard, _) = unbounded();
        let (navigate, _) = unbounded();
        let (fetch, _) = unbounded();
        let (anchor_tx, _) = unbounded();
        let (cursor_tx, _) = unbounded();
        let state = BlitzState::new(
            wake,
            clipboard,
            navigate,
            fetch,
            ResourceCache::default(),
            Vec::new(),
            None,
            anchor_tx,
            cursor_tx,
        );
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        state.send(move |_| {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("renderer should start the blocking test task");

        let (loaded_tx, loaded_rx) = mpsc::channel();
        let caller = thread::spawn(move || {
            let mut state = state;
            state.load("<p>Document content</p>", None);
            let _ = loaded_tx.send(());
        });
        let completed_while_renderer_was_busy =
            loaded_rx.recv_timeout(Duration::from_secs(1)).is_ok();

        let _ = release_tx.send(());
        caller.join().expect("load caller should complete");
        assert!(
            completed_while_renderer_was_busy,
            "loading should enqueue work rather than wait for the renderer"
        );
    }
}
