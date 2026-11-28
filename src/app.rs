pub mod camera;
pub mod command_bar;
pub mod damage;
pub mod document;
pub mod geometry;
pub mod interaction;
pub mod persistence;
pub mod presenter;
pub mod tile_renderer;

use std::collections::HashSet;
use std::ffi::OsStr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use softbuffer::{Context, Surface};
use tiny_skia::Color;
use winit::application::ApplicationHandler;
use winit::cursor::{Cursor, CursorIcon, CustomCursorSource};
use winit::dpi::PhysicalPosition;
use winit::event::{ButtonSource, ElementState, Ime, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::window::{
    ImeCapabilities, ImeEnableRequest, ImeRequest, ImeRequestData, Window, WindowAttributes,
    WindowId,
};

use crate::app::camera::{Camera, CameraSnapshot, ViewMode};
use crate::app::command_bar::{CommandBar, command_bar_rect, draw_command_bar};
use crate::app::damage::add_damage_rect;
use crate::app::document::{Document, VectorStroke};
use crate::app::geometry::{
    ERASER_FLATNESS_PX, STROKE_SAMPLE_DISTANCE_PX, STROKE_SIMPLIFICATION_RATIO,
    stroke_touched_by_eraser,
};
use crate::app::interaction::{HeldInputs, Interaction, InteractionMode, STROKE_PALETTE};
use crate::app::persistence::{
    AUTOSAVE_INTERVAL, AutosaveCommand, AutosaveCompletion, AutosaveState, AutosaveWorker,
    resolve_save_as_document_path,
};
use crate::app::tile_renderer::TileRenderer;
use crate::{
    WRITING_ZOOM,
    app::{damage::PixelRect, presenter::Presenter},
    log_error,
};

// Used when winit cannot report the current monitor's refresh rate.
const DEFAULT_FRAME_INTERVAL: Duration = Duration::from_micros(16_667); // ~60 FPS

// Keyboard camera navigation uses most of the viewport per page jump while
// retaining overlap for orientation. Shift provides a smaller nudge.
const PAGE_PAN_FRACTION: f32 = 0.85;
const NUDGE_PAN_FRACTION: f32 = 0.10;

// Overview is a read-only, fit-to-document view. Its framebuffer is rendered
// directly from the vector document and is not stored in the writing tile cache.
const OVERVIEW_MARGIN_FRACTION: f32 = 0.05;
const MIN_OVERVIEW_ZOOM: f32 = 0.0001;

// --- Application & Two-Stage Rendering State ---

pub struct MathCanvasApp {
    window: Option<Rc<dyn Window>>,
    document: Document,
    camera: Camera,
    view_mode: ViewMode,
    overview_toggle_down: bool,
    // A primary press used to navigate out of overview must be consumed until
    // its matching release, so it cannot turn into a drawing/erasing gesture.
    overview_pointer_suppressed: bool,
    interaction: Interaction,
    tile_renderer: TileRenderer,
    presenter: Presenter,
    redraw_wanted: bool,
    frame_interval: Duration,
    last_present: Option<Instant>,
    autosave: AutosaveState,
    autosave_worker: Option<AutosaveWorker>,
    event_loop_proxy: Option<EventLoopProxy>,
    initial_view_center: Option<[f32; 2]>,
    command_bar: CommandBar,
    // Defer IME shutdown until the command bar's cleared frame has actually
    // been presented. This keeps platform IME work from delaying its dismissal.
    disable_ime_after_redraw: bool,
    #[cfg(debug_assertions)]
    presents_in_window: u32,
    #[cfg(debug_assertions)]
    present_window_started: Option<Instant>,
}

impl Default for MathCanvasApp {
    fn default() -> Self {
        Self {
            window: None,
            document: Document::default(),
            camera: Camera::default(),
            view_mode: ViewMode::Writing,
            overview_toggle_down: false,
            overview_pointer_suppressed: false,
            interaction: Interaction::default(),
            tile_renderer: TileRenderer::default(),
            presenter: Presenter::default(),
            redraw_wanted: false,
            frame_interval: DEFAULT_FRAME_INTERVAL,
            last_present: None,
            autosave: AutosaveState::default(),
            autosave_worker: None,
            event_loop_proxy: None,
            initial_view_center: None,
            command_bar: CommandBar::default(),
            disable_ime_after_redraw: false,
            #[cfg(debug_assertions)]
            presents_in_window: 0,
            #[cfg(debug_assertions)]
            present_window_started: None,
        }
    }
}

impl MathCanvasApp {
    pub fn new(
        document: Document,
        path: Option<PathBuf>,
        initial_view_center: Option<[f32; 2]>,
        proxy: EventLoopProxy,
    ) -> std::io::Result<Self> {
        let mut app = Self::default();
        app.document = document;
        app.autosave.path = path;
        app.initial_view_center = initial_view_center;
        app.event_loop_proxy = Some(proxy.clone());
        if app.autosave.path.is_some() {
            app.autosave_worker = Some(AutosaveWorker::spawn(proxy)?);
        }
        Ok(app)
    }

    // Return the centre of the Writing-mode camera in document/world
    // coordinates. Overview has its own temporary camera, so use its saved
    // writing-camera pan instead. During a pointer-pan gesture include the
    // currently displayed preview offset, not just the pre-gesture camera.
    fn writing_view_center_world(&self) -> Option<[f32; 2]> {
        let (width, height) = self.presenter.frame_dimensions()?;
        let pan = match (&self.view_mode, &self.interaction.mode) {
            (ViewMode::Overview { writing_camera }, _) => writing_camera.pan,
            (ViewMode::Writing, InteractionMode::Panning { origin, offset, .. }) => [
                origin[0].saturating_add(offset[0]),
                origin[1].saturating_add(offset[1]),
            ],
            (ViewMode::Writing, _) => self.camera.pan,
        };

        Some([
            (width as f32 * 0.5 - pan[0] as f32) / WRITING_ZOOM,
            (height as f32 * 0.5 - pan[1] as f32) / WRITING_ZOOM,
        ])
    }

    // Serialize a consistent byte snapshot on the main thread. The viewport
    // centre is piggybacked on this save and does not create its own save event.
    fn serialize_snapshot_for_save(&self) -> Result<Vec<u8>, String> {
        let view_center = self.writing_view_center_world().ok_or_else(|| {
            "cannot determine viewport centre before the window is initialized".to_owned()
        })?;
        self.document
            .serialize_for_save(view_center)
            .map_err(|error| error.to_string())
    }

    fn restore_initial_view_center_if_ready(&mut self) {
        let Some((width, height)) = self.presenter.frame_dimensions() else {
            return;
        };
        let Some(center) = self.initial_view_center.take() else {
            return;
        };
        self.camera.pan = Camera::pan_for_world_center(center, width, height);
    }

    fn mark_document_dirty(&mut self) {
        self.autosave.mark_dirty();
    }

    fn command_bar_region(&self) -> Option<PixelRect> {
        let (width, height) = self.presenter.frame_dimensions()?;
        Some(command_bar_rect(width, height))
    }

    // Restore the canvas beneath the command bar before repainting the overlay.
    // This keeps command UI out of the persistent tile cache and document data.
    fn refresh_command_bar(&mut self) {
        let Some(rect) = self.command_bar_region() else {
            return;
        };
        if self.command_bar.active {
            // The bar is fully opaque, so repainting its background is enough;
            // copying the canvas tiles underneath on every keystroke is wasted.
            if let Some(frame) = self.presenter.frame_mut() {
                draw_command_bar(frame, &self.command_bar);
            }
        } else if !self.view_mode.is_overview() {
            // When closing, restore the canvas that the opaque bar covered.
            self.composite_tiles_into_frame(rect);
        }
        self.presenter.add_damage(rect);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn set_command_bar_ime_enabled(&self, enabled: bool) {
        let Some(window) = self.window.as_ref() else {
            return;
        };

        let request = if enabled {
            // The command bar currently doesn't provide IME cursor-area,
            // surrounding-text, or hint metadata. An empty capability set
            // preserves the old IME-enable behavior without advertising
            // metadata that we do not actually supply.
            let enable_request =
                ImeEnableRequest::new(ImeCapabilities::new(), ImeRequestData::default())
                    .expect("empty IME capabilities and request data are compatible");
            ImeRequest::Enable(enable_request)
        } else {
            ImeRequest::Disable
        };

        if let Err(error) = window.request_ime_update(request) {
            error_log!(
                "failed to {} IME for command bar: {error:?}",
                if enabled { "enable" } else { "disable" }
            );
        }
    }

    fn open_command_bar(&mut self) {
        if self.command_bar.active
            || self.view_mode.is_overview()
            || !matches!(&self.interaction.mode, InteractionMode::Idle)
        {
            return;
        }
        self.command_bar.active = true;
        self.command_bar.input.clear();
        self.command_bar.cursor = 0;
        self.command_bar.preedit.clear();
        self.command_bar.message = None;
        self.set_command_bar_ime_enabled(true);
        self.refresh_command_bar();
    }

    // Escape and successful command execution use the deferred variant so the
    // cleared command-bar strip is presented before asking the platform IME to
    // shut down. Focus loss uses the immediate variant below.
    fn close_command_bar_after_redraw(&mut self) {
        if !self.command_bar.active {
            return;
        }
        self.command_bar.reset();
        self.disable_ime_after_redraw = true;
        self.refresh_command_bar();
    }

    fn close_command_bar(&mut self) {
        let was_active = self.command_bar.active;
        if !was_active && !self.disable_ime_after_redraw {
            return;
        }
        self.command_bar.reset();
        self.disable_ime_after_redraw = false;
        self.set_command_bar_ime_enabled(false);
        if was_active {
            self.refresh_command_bar();
        }
    }

    fn save_as_document(&mut self, requested_path: &str) -> Result<PathBuf, String> {
        if self.autosave.path.is_some() {
            return Err(
                "this canvas already has an associated file; Save As currently applies to temporary canvases"
                    .to_owned(),
            );
        }
        let requested_path = requested_path.trim();
        if requested_path.is_empty() {
            return Err("usage: :saveas <relative-document-path>".to_owned());
        }

        let (path, exists) = resolve_save_as_document_path(OsStr::new(requested_path))?;
        if exists {
            return Err(format!(
                "{} already exists; choose a different document name",
                path.display()
            ));
        }

        // Serialize before associating the path. If serialization or worker
        // startup fails, the canvas remains a normal temporary document.
        let bytes = self.serialize_snapshot_for_save()?;
        if self.autosave_worker.is_none() {
            let proxy = self
                .event_loop_proxy
                .as_ref()
                .ok_or_else(|| "event loop is unavailable; cannot start autosaving".to_owned())?
                .clone();
            let worker = AutosaveWorker::spawn(proxy)
                .map_err(|error| format!("could not start autosave worker: {error}"))?;
            self.autosave_worker = Some(worker);
        }

        let request_id = self.autosave.next_request_id;
        let send_result = self
            .autosave_worker
            .as_ref()
            .expect("worker was created above")
            .command_sender
            .send(AutosaveCommand::Write {
                request_id,
                path: path.clone(),
                bytes,
                replace_existing: false,
            });

        if let Err(error) = send_result {
            self.autosave_worker.take();
            return Err(format!("could not queue initial document save: {error}"));
        }

        self.autosave.next_request_id = request_id.wrapping_add(1);
        self.autosave.path = Some(path.clone());
        self.autosave.dirty = false;
        self.autosave.deadline = None;
        self.autosave.save_in_progress = true;
        self.autosave.in_flight_id = Some(request_id);
        self.autosave.initial_save_request = Some(request_id);
        Ok(path)
    }

    fn execute_command_bar(&mut self) {
        let line = self.command_bar.input.trim().to_owned();
        let command_end = line.find(char::is_whitespace).unwrap_or(line.len());
        let command = &line[..command_end];
        let argument = line[command_end..].trim();

        let result = match command {
            "saveas" => self.save_as_document(argument),
            _ => Err(
                "unknown command; available command: :saveas <relative-document-path>".to_owned(),
            ),
        };

        match result {
            Ok(_path) => {
                debug_log!(
                    "[math-canvas] initial save queued to {}; autosaving enabled",
                    _path.display()
                );
                self.close_command_bar_after_redraw();
            }
            Err(error) => {
                self.command_bar.message = Some(error);
                self.refresh_command_bar();
            }
        }
    }

    fn handle_command_bar_key(&mut self, key: Key, pressed: bool) {
        if !pressed {
            return;
        }

        let changed = match key {
            Key::Named(NamedKey::Escape) => {
                self.close_command_bar_after_redraw();
                return;
            }
            Key::Named(NamedKey::Enter) => {
                self.execute_command_bar();
                return;
            }
            Key::Named(NamedKey::Backspace) => {
                if self.interaction.inputs.control {
                    self.command_bar.backspace_word()
                } else {
                    self.command_bar.backspace()
                }
            }
            Key::Named(NamedKey::Delete) => self.command_bar.delete_forward(),
            Key::Named(NamedKey::ArrowLeft) => self.command_bar.move_left(),
            Key::Named(NamedKey::ArrowRight) => self.command_bar.move_right(),
            Key::Named(NamedKey::Home) => {
                if self.command_bar.cursor != 0 {
                    self.command_bar.cursor = 0;
                    true
                } else {
                    false
                }
            }
            Key::Named(NamedKey::End) => {
                let end = self.command_bar.input.len();
                if self.command_bar.cursor != end {
                    self.command_bar.cursor = end;
                    true
                } else {
                    false
                }
            }
            _ => false,
        };

        if changed {
            self.refresh_command_bar();
        }
    }

    fn start_autosave_if_due(&mut self, now: Instant) {
        if !self.autosave.dirty || self.autosave.save_in_progress {
            return;
        }
        let Some(deadline) = self.autosave.deadline else {
            return;
        };
        if now < deadline {
            return;
        }
        let Some(path) = self.autosave.path.clone() else {
            return;
        };
        let Some(worker) = self.autosave_worker.as_ref() else {
            return;
        };

        // Serialization intentionally remains on the main thread. Only the
        // resulting independent byte buffer crosses the worker boundary.
        let bytes = match self.serialize_snapshot_for_save() {
            Ok(bytes) => bytes,
            Err(error) => {
                error_log!("document serialization failed: {error}");
                self.autosave.deadline = Some(now + AUTOSAVE_INTERVAL);
                return;
            }
        };

        let request_id = self.autosave.next_request_id;
        match worker.command_sender.send(AutosaveCommand::Write {
            request_id,
            path,
            bytes,
            replace_existing: true,
        }) {
            Ok(()) => {
                self.autosave.next_request_id = request_id.wrapping_add(1);
                self.autosave.dirty = false;
                self.autosave.deadline = None;
                self.autosave.save_in_progress = true;
                self.autosave.in_flight_id = Some(request_id);
            }
            Err(error) => {
                error_log!("could not queue autosave: {error}");
                self.autosave.deadline = Some(now + AUTOSAVE_INTERVAL);
            }
        }
    }

    fn process_autosave_completions(&mut self) {
        let completions: Vec<AutosaveCompletion> = self
            .autosave_worker
            .as_ref()
            .map(|worker| worker.completion_receiver.try_iter().collect())
            .unwrap_or_default();

        for completion in completions {
            if self.autosave.in_flight_id != Some(completion.request_id) {
                continue;
            }
            let was_initial_save =
                self.autosave.initial_save_request == Some(completion.request_id);
            if was_initial_save {
                self.autosave.initial_save_request = None;
            }
            self.autosave.save_in_progress = false;
            self.autosave.in_flight_id = None;

            match completion.result {
                Ok(()) if was_initial_save => {
                    debug_log!("[math-canvas] Save As completed; autosaving enabled");
                }
                Ok(()) => debug_log!("[math-canvas] autosaved"),
                Err(error) if was_initial_save => {
                    error_log!("Save As failed; canvas remains temporary: {error}");
                    // The initial create is deliberately no-clobber. If it
                    // failed, detach the path so no later autosave can replace
                    // a file that appeared at the destination in the meantime.
                    self.autosave.path = None;
                    self.autosave.deadline = None;
                    self.autosave.dirty = true;
                }
                Err(error) => {
                    error_log!("autosave failed: {error}");
                    // If no newer edit arrived during the failed save, restore
                    // the dirty state and retry after another interval. Otherwise
                    // retain the deadline already started by that newer edit.
                    if !self.autosave.dirty {
                        self.autosave.dirty = true;
                        self.autosave.deadline = Some(Instant::now() + AUTOSAVE_INTERVAL);
                    } else if self.autosave.deadline.is_none() {
                        self.autosave.deadline = Some(Instant::now() + AUTOSAVE_INTERVAL);
                    }
                }
            }
        }

        self.start_autosave_if_due(Instant::now());
    }

    fn save_and_stop_worker(&mut self) {
        // Save As initially creates the destination without replacing anything.
        // If the window closes before that operation completes, wait for its
        // result before deciding whether a replace-existing final snapshot is
        // safe. Otherwise an initial no-clobber failure could be followed by a
        // final save that overwrites a file which appeared at the destination.
        if let Some(initial_request) = self.autosave.initial_save_request {
            let initial_result = self.autosave_worker.as_ref().and_then(|worker| {
                loop {
                    match worker.completion_receiver.recv() {
                        Ok(completion) if completion.request_id == initial_request => {
                            break Some(completion.result);
                        }
                        // There should be no other outstanding request while
                        // the initial Save As is in flight, but ignore any
                        // unrelated stale completion defensively.
                        Ok(_) => continue,
                        Err(_) => break None,
                    }
                }
            });

            self.autosave.initial_save_request = None;
            self.autosave.save_in_progress = false;
            self.autosave.in_flight_id = None;

            match initial_result {
                Some(Ok(())) => {
                    debug_log!("[math-canvas] initial Save As completed during shutdown");
                }
                Some(Err(error)) => {
                    error_log!("initial Save As failed during shutdown: {error}");
                    self.autosave.path = None;
                    self.autosave.dirty = true;
                    self.autosave.deadline = None;
                }
                None => {
                    error_log!("autosave worker exited before confirming initial Save As");
                    self.autosave.path = None;
                    self.autosave.dirty = true;
                    self.autosave.deadline = None;
                }
            }
        }

        // Always queue one final snapshot for an associated document, even when
        // no strokes are dirty. This captures view-only navigation since the
        // previous autosave without making camera movement trigger a save.
        // FIFO worker ordering ensures this is the last snapshot renamed into place.
        let mut awaited_request = None;
        let mut final_snapshot_queued = false;

        if let (Some(path), Some(worker)) =
            (self.autosave.path.clone(), self.autosave_worker.as_ref())
        {
            match self.serialize_snapshot_for_save() {
                Ok(bytes) => {
                    let request_id = self.autosave.next_request_id;
                    match worker.command_sender.send(AutosaveCommand::Write {
                        request_id,
                        path,
                        bytes,
                        replace_existing: true,
                    }) {
                        Ok(()) => {
                            awaited_request = Some(request_id);
                            final_snapshot_queued = true;
                            self.autosave.next_request_id = request_id.wrapping_add(1);
                            self.autosave.dirty = false;
                            self.autosave.deadline = None;
                            self.autosave.save_in_progress = true;
                            self.autosave.in_flight_id = Some(request_id);
                        }
                        Err(error) => {
                            error_log!("could not queue final save: {error}");
                        }
                    }
                }
                Err(error) => {
                    error_log!("final document serialization failed: {error}");
                }
            }
        }

        if self.autosave.dirty && self.autosave.path.is_some() && !final_snapshot_queued {
            error_log!("closing with document changes that could not be queued for saving");
        }

        if let Some(worker) = self.autosave_worker.as_mut() {
            if let Err(error) = worker.shutdown_and_join() {
                error_log!("autosave worker shutdown failed: {error}");
            }

            let mut awaited_result = None;
            for completion in worker.completion_receiver.try_iter() {
                if Some(completion.request_id) == awaited_request {
                    awaited_result = Some(completion.result);
                }
            }

            if awaited_request.is_some() {
                match awaited_result {
                    Some(Ok(())) => debug_log!("[math-canvas] final autosave completed"),
                    Some(Err(error)) => error_log!("final autosave failed: {error}"),
                    None => error_log!("autosave worker exited without confirming the final save"),
                }
            }
        }
    }

    fn register_stroke_in_tiles(&mut self, stroke_id: usize, bounds: [f32; 4]) {
        // Document already indexed the stroke atomically when it was appended.
        self.tile_renderer
            .append_stroke_to_cached_tiles(&self.document, stroke_id, bounds);
    }

    fn screen_to_world(&self, pos: PhysicalPosition<f64>) -> [f32; 2] {
        self.camera.screen_to_world(pos)
    }

    fn add_pending_tile_damage(&mut self, rect: PixelRect) {
        self.tile_renderer.add_frame_damage(rect);
    }

    fn refresh_pending_tile_damage(&mut self) {
        if !self.tile_renderer.has_frame_damage() {
            return;
        }

        let damages = self.tile_renderer.take_frame_damage();
        // Recompose only the affected regions. Separate regions stay separate,
        // which is important for long diagonal strokes and multi-stroke erases.
        for damage in damages {
            self.composite_tiles_into_frame(damage);
        }
        if let InteractionMode::Drawing { rendered, .. } = &mut self.interaction.mode {
            // Recomposition may have overwritten parts of the live preview.
            *rendered = 1;
        }
    }

    // Rebuild or composite only tiles intersecting a framebuffer rectangle.
    // Tiles are written directly into the display pixmap; empty tiles remain
    // implicit background and therefore consume no cached raster memory.

    fn composite_tiles_into_frame(&mut self, rect: PixelRect) {
        debug_assert!(!self.view_mode.is_overview());
        debug_assert_eq!(self.camera.zoom, WRITING_ZOOM);
        self.tile_renderer.composite_into_frame(
            &mut self.document,
            &self.camera,
            &mut self.presenter,
            rect,
        );
    }

    // Pan the canvas in screen-space increments using H/J/K/L. A page jump
    // covers most of the viewport while retaining overlap with the previous
    // view; Shift turns it into a smaller viewport-relative nudge. These
    // changes use the normal dirty-frame and refresh-rate scheduling path.
    fn pan_by_keyboard(&mut self, key: char) {
        if !matches!(&self.interaction.mode, InteractionMode::Idle) {
            // Do not interrupt an active pen, eraser, or pointer-pan gesture.
            return;
        }

        let Some((width, height)) = self.presenter.frame_dimensions() else {
            return;
        };
        let fraction = if self.interaction.inputs.shift {
            NUDGE_PAN_FRACTION
        } else {
            PAGE_PAN_FRACTION
        };
        let step_x = (width as f32 * fraction).round().max(1.0) as i32;
        let step_y = (height as f32 * fraction).round().max(1.0) as i32;

        // H/J/K/L move the viewport in the standard Vim directions.
        // Camera pan translates canvas content in the opposite direction,
        // so the transform delta is intentionally inverted here.
        let (dx, dy) = match key {
            'h' => (step_x, 0),  // viewport left; content moves right
            'j' => (0, -step_y), // viewport down; content moves up
            'k' => (0, step_y),  // viewport up; content moves down
            'l' => (-step_x, 0), // viewport right; content moves left
            _ => return,
        };

        self.camera.pan_by(dx, dy);
        self.tile_renderer.mark_frame_dirty();
        self.schedule_redraw();
    }

    // Every interactive input path shares one leading-edge frame throttle.
    // The first requested frame after idle is immediate; later ones are due
    // one monitor interval after the last successful presentation.
    fn schedule_redraw(&mut self) {
        self.redraw_wanted = true;
    }

    // The pan preview uses an integer offset relative to pointer-down. Commit
    // that exact displayed offset before returning to Idle (release, resize,
    // or focus loss), keeping the writing camera integer-aligned at all times.
    fn settle_pan_interaction(&mut self) {
        let previous = std::mem::replace(&mut self.interaction.mode, InteractionMode::Idle);
        match previous {
            InteractionMode::Panning { origin, offset, .. } => {
                self.camera.pan = [
                    origin[0].saturating_add(offset[0]),
                    origin[1].saturating_add(offset[1]),
                ];
            }
            other => self.interaction.mode = other,
        }
    }

    // Avoid re-arming the platform timer when the effective control flow did
    // not change. In particular, repeated input events share one fixed deadline.
    fn set_control_flow_if_changed(event_loop: &dyn ActiveEventLoop, control_flow: ControlFlow) {
        if event_loop.control_flow() != control_flow {
            event_loop.set_control_flow(control_flow);
        }
    }

    // Winit 0.31 exposes the active mode through current_monitor() and
    // MonitorHandle::current_video_mode(). A missing mode (common on some
    // compositors) falls back to 60 Hz.
    fn update_frame_interval(&mut self) {
        let refresh_millihertz = self
            .window
            .as_ref()
            .and_then(|window| window.current_monitor())
            .and_then(|monitor| monitor.current_video_mode())
            .and_then(|mode| mode.refresh_rate_millihertz());

        self.frame_interval = refresh_millihertz
            .map(|rate| Duration::from_nanos(1_000_000_000_000_u64 / u64::from(rate.get())))
            .unwrap_or(DEFAULT_FRAME_INTERVAL);
    }

    fn ensure_frame_current(&mut self) {
        if self.tile_renderer.frame_is_dirty() {
            self.rebuild_frame_from_tiles();
            self.tile_renderer.mark_frame_clean();
        } else {
            self.refresh_pending_tile_damage();
        }
    }

    fn draw_pending_preview_segments(&mut self) -> Vec<PixelRect> {
        let width = self.interaction.stroke_width;
        let camera = &self.camera;
        let presenter = &mut self.presenter;
        match &mut self.interaction.mode {
            InteractionMode::Drawing {
                points,
                rendered,
                color,
            } => presenter.draw_preview_segments(points, rendered, camera, *color, width),
            _ => Vec::new(),
        }
    }

    // Palette selection only changes the active tool state and cursor. It does
    // not invalidate or redraw the canvas; committed and in-progress strokes
    // retain the colour captured when they started.
    fn select_stroke_color(&mut self, palette_index: usize, event_loop: &dyn ActiveEventLoop) {
        let Some(&color) = STROKE_PALETTE.get(palette_index) else {
            return;
        };
        if self.interaction.stroke_color == color {
            return;
        }

        self.interaction.stroke_color = color;
        self.update_brush_cursor(event_loop);
    }

    fn erase_strokes_between(
        &mut self,
        from_screen: PhysicalPosition<f64>,
        to_screen: PhysicalPosition<f64>,
    ) -> bool {
        let from = self.screen_to_world(from_screen);
        let to = self.screen_to_world(to_screen);

        // Same world-space radius as half the normal brush width.
        let eraser_radius = self.interaction.stroke_width * 0.5;
        let flatness_tolerance = ERASER_FLATNESS_PX / self.camera.zoom;

        // Query only spatial cells intersected by the swept eraser capsule.
        let query_bounds = [
            from[0].min(to[0]) - eraser_radius,
            from[1].min(to[1]) - eraser_radius,
            from[0].max(to[0]) + eraser_radius,
            from[1].max(to[1]) + eraser_radius,
        ];
        let mut removed_ids: HashSet<usize> = HashSet::new();
        let mut damages = Vec::new();
        {
            // Split the field borrows so the document can drive the query
            // callback while damage calculation reads the presenter/camera.
            let document = &mut self.document;
            let presenter = &self.presenter;
            let camera = &self.camera;
            document.for_each_stroke_render_data_intersecting(
                query_bounds,
                |stroke_id, stroke, _path| {
                    if stroke_touched_by_eraser(stroke, from, to, eraser_radius, flatness_tolerance)
                    {
                        removed_ids.insert(stroke_id);
                        for stroke_damage in presenter.stroke_damage_rects(stroke, camera) {
                            add_damage_rect(&mut damages, stroke_damage);
                        }
                    }
                },
            );
        }

        if removed_ids.is_empty() {
            return false;
        }

        for stroke in self.document.remove_strokes(&removed_ids) {
            self.tile_renderer.invalidate_bounds(stroke.bounds);
        }
        self.mark_document_dirty();
        for damage in damages {
            self.add_pending_tile_damage(damage);
        }
        true
    }

    fn update_brush_cursor(&self, event_loop: &dyn ActiveEventLoop) {
        // Match the displayed brush diameter.
        let diameter = (self.interaction.stroke_width * self.camera.zoom).max(1.0);
        let radius = diameter * 0.5;

        // Leave a little transparent padding around the circle.
        let padding = 2u16;

        let mut size = (diameter.ceil() as u16).saturating_add(padding * 2).max(5);

        // Use an odd-sized image for an exact centre hotspot.
        if size % 2 == 0 {
            size += 1;
        }

        // Keep the cursor image reasonably small.
        size = size.min(127);

        let center = (size / 2) as f32;

        let color = if self.presenter.is_inverted() {
            [
                255 - self.interaction.stroke_color[0],
                255 - self.interaction.stroke_color[1],
                255 - self.interaction.stroke_color[2],
                self.interaction.stroke_color[3],
            ]
        } else {
            self.interaction.stroke_color
        };

        // RGBA buffer. CustomCursor expects non-premultiplied alpha.
        let mut rgba = vec![0u8; size as usize * size as usize * 4];

        for y in 0..size {
            for x in 0..size {
                let dx = x as f32 - center;
                let dy = y as f32 - center;

                let distance = (dx * dx + dy * dy).sqrt();

                // Simple antialiased circular edge.
                let coverage = (radius + 0.5 - distance).clamp(0.0, 1.0);

                if coverage > 0.0 {
                    let index = (y as usize * size as usize + x as usize) * 4;

                    rgba[index] = color[0];
                    rgba[index + 1] = color[1];
                    rgba[index + 2] = color[2];

                    rgba[index + 3] = (color[3] as f32 * coverage).round() as u8;
                }
            }
        }

        // Create the cursor image source.
        let source = match CustomCursorSource::from_rgba(rgba, size, size, size / 2, size / 2) {
            Ok(source) => source,
            Err(err) => {
                error_log!("failed to create brush cursor image: {err:?}");
                return;
            }
        };

        // Create the platform-specific cursor.
        let cursor = match event_loop.create_custom_cursor(source) {
            Ok(cursor) => cursor,
            Err(err) => {
                error_log!("failed to create platform cursor: {err:?}");
                return;
            }
        };

        // Install the cursor.
        if let Some(window) = &self.window {
            window.set_cursor(Cursor::Custom(cursor));
        }
    }

    fn rebuild_frame_from_tiles(&mut self) {
        let Some(pixmap) = self.presenter.frame() else {
            return;
        };
        let full = PixelRect::full(pixmap.width(), pixmap.height());
        self.composite_tiles_into_frame(full);

        // The frame pixmap now represents the current camera position.
    }

    fn overview_camera_for_size(&self, width: u32, height: u32) -> (f32, [i32; 2]) {
        let Some(bounds) = self.document.content_bounds() else {
            // An empty document has nothing to fit. Keep a neutral camera and
            // show the normal empty canvas background.
            return (1.0, [0, 0]);
        };

        let available_width = (width as f32 * (1.0 - 2.0 * OVERVIEW_MARGIN_FRACTION)).max(1.0);
        let available_height = (height as f32 * (1.0 - 2.0 * OVERVIEW_MARGIN_FRACTION)).max(1.0);
        let document_width = (bounds[2] - bounds[0]).max(1.0e-3);
        let document_height = (bounds[3] - bounds[1]).max(1.0e-3);

        // Overview is strictly a zoom-out view: a small document is shown at
        // the normal writing scale rather than magnified beyond 1.0x.
        let zoom = (available_width / document_width)
            .min(available_height / document_height)
            .clamp(MIN_OVERVIEW_ZOOM, WRITING_ZOOM);

        let document_center_x = (bounds[0] + bounds[2]) * 0.5;
        let document_center_y = (bounds[1] + bounds[3]) * 0.5;
        let pan = [
            (width as f32 * 0.5 - document_center_x * zoom).round() as i32,
            (height as f32 * 0.5 - document_center_y * zoom).round() as i32,
        ];
        (zoom, pan)
    }

    // Overview is deliberately a one-shot vector-to-frame render. It does not
    // populate or mutate the writing tile cache; the writing frame is marked
    // dirty on entry and rebuilt from its existing cache when overview exits.
    fn render_overview_frame(&mut self) -> bool {
        let Some((width, height)) = self.presenter.frame_dimensions() else {
            return false;
        };

        let (zoom, pan) = self.overview_camera_for_size(width, height);
        self.camera.zoom = zoom;
        self.camera.pan = pan;
        let transform = self.camera.transform();

        let (document, presenter) = (&self.document, &mut self.presenter);
        let Some(frame) = presenter.frame_mut() else {
            return false;
        };
        frame.fill(Color::from_rgba8(0, 0, 0, 255));

        // Entries are kept in insertion order, which is the document's z-order.
        // Tombstones are skipped without allocating a temporary stroke list.
        for entry in document.entries.iter().flatten() {
            entry.stroke.draw_to_pixmap(&entry.path, frame, transform);
        }
        true
    }

    fn enter_overview(&mut self) {
        // Do not discard an in-progress stroke, erase, or pointer-pan gesture.
        if !matches!(&self.interaction.mode, InteractionMode::Idle) {
            return;
        }

        let writing_camera = CameraSnapshot {
            pan: self.camera.pan,
        };
        self.view_mode = ViewMode::Overview { writing_camera };
        // Clear latched tool keys so a key released during read-only overview
        // cannot leave a modifier/tool stuck on when writing resumes. Preserve
        // Shift because ModifiersChanged continues to track it in overview.
        self.interaction.inputs.space = false;
        self.interaction.inputs.erase = false;
        self.interaction.inputs.invert = false;
        self.redraw_wanted = false;

        // The shared canonical pixmap will now contain the overview image. Force
        // a complete writing-frame rebuild when restoring the saved camera.
        self.tile_renderer.mark_frame_dirty();
        if self.render_overview_frame() {
            self.presenter.mark_full_damage();
        }

        if let Some(window) = &self.window {
            window.set_cursor(Cursor::Icon(CursorIcon::Default));
            window.request_redraw();
        }
    }

    fn exit_overview(&mut self, event_loop: &dyn ActiveEventLoop) {
        let ViewMode::Overview { writing_camera } = self.view_mode else {
            return;
        };

        self.view_mode = ViewMode::Writing;
        self.camera.pan = writing_camera.pan;
        self.camera.zoom = WRITING_ZOOM;
        self.redraw_wanted = false;

        // Reconstruct the original writing view from its persistent tile cache.
        self.tile_renderer.mark_frame_dirty();
        self.ensure_frame_current();
        self.presenter.mark_full_damage();
        self.update_brush_cursor(event_loop);

        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    // A primary click in overview selects a world-space location and opens the
    // writing view with that location centred. This is navigation only: the
    // initiating press is consumed separately by overview_pointer_suppressed
    // until its release arrives.
    fn navigate_from_overview(
        &mut self,
        position: PhysicalPosition<f64>,
        event_loop: &dyn ActiveEventLoop,
    ) {
        if !self.view_mode.is_overview() {
            return;
        }

        let Some((width, height)) = self.presenter.frame_dimensions() else {
            self.exit_overview(event_loop);
            return;
        };

        // Convert using the overview camera before replacing it with the fixed
        // writing camera. Physical pointer coordinates match framebuffer pixels.
        let world = self.screen_to_world(position);
        let new_pan = [
            (width as f32 * 0.5 - world[0] * WRITING_ZOOM).round() as i32,
            (height as f32 * 0.5 - world[1] * WRITING_ZOOM).round() as i32,
        ];

        self.view_mode = ViewMode::Writing;
        self.camera.zoom = WRITING_ZOOM;
        self.camera.pan = new_pan;
        self.camera.update_cursor(position);
        self.redraw_wanted = false;

        // Rebuild from the existing writing-scale tile cache. No overview tiles
        // or new persistent caches are created by this navigation operation.
        self.tile_renderer.mark_frame_dirty();
        self.ensure_frame_current();
        self.presenter.mark_full_damage();
        self.update_brush_cursor(event_loop);

        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn toggle_overview(&mut self, event_loop: &dyn ActiveEventLoop) {
        if self.view_mode.is_overview() {
            self.exit_overview(event_loop);
        } else {
            self.enter_overview();
        }
    }

    fn toggle_invert_contrast(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.presenter.toggle_invert();

        // The canonical pixmap remains unchanged; inversion is applied while
        // copying pixels into softbuffer. Mark the whole presentation dirty.
        self.presenter.mark_full_damage();
        self.update_brush_cursor(event_loop);
        if let Some(win) = &self.window {
            win.request_redraw();
        }
    }

    fn render(&mut self) -> bool {
        self.presenter.render(&self.interaction.mode)
    }

    fn record_successful_present(&mut self, started: Instant) {
        self.last_present = Some(started);

        // Lightweight debug instrumentation for checking the delivered
        // presentation rate while drawing or navigating the canvas.
        #[cfg(debug_assertions)]
        {
            match self.present_window_started {
                Some(window_started) => {
                    self.presents_in_window += 1;
                    let elapsed = window_started.elapsed();
                    if elapsed >= Duration::from_secs(1) {
                        let presents_per_second =
                            f64::from(self.presents_in_window) / elapsed.as_secs_f64();
                        debug_log!("[math-canvas] presents: {presents_per_second:.1} FPS");
                        self.presents_in_window = 0;
                        self.present_window_started = Some(Instant::now());
                    }
                }
                None => {
                    self.presents_in_window = 1;
                    self.present_window_started = Some(started);
                }
            }
        }
    }

    fn redraw(&mut self) {
        let started = Instant::now();
        self.redraw_wanted = false;

        // Overview's framebuffer is already rendered directly from vectors.
        // Never invoke writing-mode tile maintenance or preview drawing here.
        if self.view_mode.is_overview() {
            if self.render() {
                self.record_successful_present(started);
            }
            return;
        }

        // The canonical frame is recomposited only outside the temporary
        // pan preview. A drawing preview is replayed afterwards.
        let camera_preview_active =
            matches!(&self.interaction.mode, InteractionMode::Panning { .. });
        if !camera_preview_active {
            if self.tile_renderer.frame_is_dirty() {
                self.rebuild_frame_from_tiles();
                self.tile_renderer.mark_frame_clean();
                if let InteractionMode::Drawing { rendered, .. } = &mut self.interaction.mode {
                    *rendered = 1;
                }
            } else {
                self.refresh_pending_tile_damage();
            }
        }

        if matches!(&self.interaction.mode, InteractionMode::Drawing { .. }) {
            for damage in self.draw_pending_preview_segments() {
                self.presenter.add_damage(damage);
            }
        }
        if self.command_bar.active {
            if let (Some(rect), Some(frame)) =
                (self.command_bar_region(), self.presenter.frame_mut())
            {
                draw_command_bar(frame, &self.command_bar);
                self.presenter.add_damage(rect);
            }
        }
        let presented = self.render();
        if presented {
            self.record_successful_present(started);

            // The command bar is now visibly gone. Disable the IME afterwards
            // so any platform-side text-input shutdown cannot delay that frame.
            if self.disable_ime_after_redraw {
                self.disable_ime_after_redraw = false;
                self.set_command_bar_ime_enabled(false);
            }
        }
    }
}
impl ApplicationHandler for MathCanvasApp {
    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        let attrs = WindowAttributes::default().with_title("Math Canvas (Tiny-Skia + Winit 0.31)");
        let window: Rc<dyn Window> = Rc::from(event_loop.create_window(attrs).unwrap());

        let context = Context::new(window.clone()).unwrap();
        let mut surface = Surface::new(&context, window.clone()).unwrap();

        // Initialise using the window's current dimensions
        let size = window.surface_size();

        if let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
            surface.resize(w, h).unwrap();

            self.presenter.set_frame_size(size.width, size.height);
        }

        // The persisted centre is independent of window dimensions. Convert it
        // to the current physical-pixel pan only after the framebuffer is sized.
        self.restore_initial_view_center_if_ready();

        self.window = Some(window);
        self.update_frame_interval();
        self.presenter.set_surface(surface);

        // Initialise the native brush cursor.
        self.update_brush_cursor(event_loop);

        // Initialise the background cache.
        self.rebuild_frame_from_tiles();

        if let Some(win) = &self.window {
            win.request_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
        let now = Instant::now();
        if self.redraw_wanted {
            let due = self
                .last_present
                .map(|last| last + self.frame_interval)
                .unwrap_or(now);
            if now >= due {
                self.redraw_wanted = false;
                self.redraw();
            }
        }

        // Autosave is deadline-driven. The dirty flag is only set at document
        // mutation sites; no document scan or revision comparison is performed.
        self.start_autosave_if_due(Instant::now());

        // Arm one timer for whichever operation is due first: a throttled frame
        // or an autosave deadline. A running save wakes this loop through Winit's
        // EventLoopProxy when its worker completion arrives.
        let now = Instant::now();
        let redraw_deadline = if self.redraw_wanted {
            Some(
                self.last_present
                    .map(|last| last + self.frame_interval)
                    .unwrap_or(now),
            )
        } else {
            None
        };
        let autosave_deadline = if self.autosave.dirty && !self.autosave.save_in_progress {
            self.autosave.deadline
        } else {
            None
        };
        let next_deadline = match (redraw_deadline, autosave_deadline) {
            (Some(redraw), Some(save)) => Some(redraw.min(save)),
            (Some(redraw), None) => Some(redraw),
            (None, Some(save)) => Some(save),
            (None, None) => None,
        };
        let control_flow = next_deadline
            .filter(|deadline| *deadline > now)
            .map(ControlFlow::WaitUntil)
            .unwrap_or(ControlFlow::Wait);
        Self::set_control_flow_if_changed(event_loop, control_flow);
    }

    fn proxy_wake_up(&mut self, _event_loop: &dyn ActiveEventLoop) {
        self.process_autosave_completions();
    }

    fn window_event(
        &mut self,
        event_loop: &dyn ActiveEventLoop,
        _id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.save_and_stop_worker();
                event_loop.exit();
            }
            WindowEvent::SurfaceResized(size) => {
                self.update_frame_interval();
                if let (Some(w), Some(h)) =
                    (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
                {
                    self.presenter.resize_surface(w, h);
                    // The viewport changed, so commit the last displayed pan
                    // offset before canceling any gesture-local state.
                    self.settle_pan_interaction();
                    self.interaction.mode = InteractionMode::Idle;
                    self.redraw_wanted = false;

                    self.presenter.set_frame_size(size.width, size.height);
                    self.restore_initial_view_center_if_ready();
                    self.tile_renderer.clear_frame_damage();

                    if self.view_mode.is_overview() {
                        // The saved writing camera remains untouched. Refit only
                        // the temporary overview to the new physical viewport.
                        self.render_overview_frame();
                        self.presenter.mark_full_damage();
                    } else {
                        self.tile_renderer.mark_frame_dirty();
                    }

                    if let Some(win) = &self.window {
                        win.request_redraw();
                    }
                }
            }
            WindowEvent::Moved(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.update_frame_interval();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.interaction.inputs.shift = modifiers.state().shift_key();
                self.interaction.inputs.control = modifiers.state().control_key();
            }
            WindowEvent::Ime(ime) => {
                if self.command_bar.active {
                    match ime {
                        Ime::Commit(text) => {
                            let had_preedit = !self.command_bar.preedit.is_empty();
                            self.command_bar.preedit.clear();
                            if self.command_bar.insert_text(&text) || had_preedit {
                                self.refresh_command_bar();
                            }
                        }
                        Ime::Preedit(text, _) => {
                            if self.command_bar.preedit != text {
                                self.command_bar.preedit = text;
                                self.refresh_command_bar();
                            }
                        }
                        Ime::Disabled => {
                            if !self.command_bar.preedit.is_empty() {
                                self.command_bar.preedit.clear();
                                self.refresh_command_bar();
                            }
                        }
                        Ime::Enabled => {}
                        _ => {}
                    }
                }
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        logical_key,
                        state,
                        text,
                        ..
                    },
                ..
            } => {
                let pressed = state == ElementState::Pressed;

                // While the command bar is active, all keyboard input belongs
                // to it. In particular, F and the canvas shortcuts must not
                // leak through to the drawing surface. Printable text arrives
                // through Winit's IME Commit events.
                if self.command_bar.active {
                    if pressed {
                        if let Some(text) = text {
                            if self.command_bar.insert_text(text.as_str()) {
                                self.refresh_command_bar();
                            }
                        }
                    }
                    self.handle_command_bar_key(logical_key, pressed);
                    return;
                }

                // ':' opens the one-line command prompt when no canvas gesture
                // is in progress. The colon itself is rendered as the prompt.
                if pressed && matches!(&logical_key, Key::Character(text) if text == ":") {
                    self.open_command_bar();
                    return;
                }

                // F is edge-triggered so keyboard auto-repeat cannot rapidly
                // toggle between views. Its release is handled in either mode.
                if matches!(&logical_key, Key::Character(c) if c.eq_ignore_ascii_case("f")) {
                    if pressed {
                        if !self.overview_toggle_down {
                            self.overview_toggle_down = true;
                            self.toggle_overview(event_loop);
                        }
                    } else {
                        self.overview_toggle_down = false;
                    }
                    return;
                }

                if matches!(&logical_key, Key::Named(NamedKey::Escape)) {
                    if pressed && self.view_mode.is_overview() {
                        self.exit_overview(event_loop);
                    }
                    return;
                }

                // Overview is read-only: ignore every application shortcut other
                // than F/Escape. Window lifecycle and redraw events still work.
                if self.view_mode.is_overview() {
                    return;
                }

                match logical_key {
                    Key::Character(ref c)
                        if pressed
                            && (c.eq_ignore_ascii_case("h")
                                || c.eq_ignore_ascii_case("j")
                                || c.eq_ignore_ascii_case("k")
                                || c.eq_ignore_ascii_case("l")) =>
                    {
                        if let Some(key) = c.chars().next().map(|ch| ch.to_ascii_lowercase()) {
                            self.pan_by_keyboard(key);
                        }
                    }
                    Key::Character(ref c)
                        if pressed
                            && (c == "1"
                                || c == "2"
                                || c == "3"
                                || c == "4"
                                || c == "5"
                                || c == "6"
                                || c == "7"
                                || c == "8"
                                || c == "9") =>
                    {
                        let palette_index = match c.as_str() {
                            "1" => 0,
                            "2" => 1,
                            "3" => 2,
                            "4" => 3,
                            "5" => 4,
                            "6" => 5,
                            "7" => 6,
                            "8" => 7,
                            "9" => 8,
                            _ => unreachable!("guard only accepts palette digits 1-9"),
                        };
                        self.select_stroke_color(palette_index, event_loop);
                    }
                    Key::Character(ref c) if c == " " => self.interaction.inputs.space = pressed,
                    Key::Character(ref c) if c.eq_ignore_ascii_case("i") => {
                        if pressed && !self.interaction.inputs.invert {
                            self.interaction.inputs.invert = true;
                            self.toggle_invert_contrast(event_loop);
                        } else if !pressed {
                            self.interaction.inputs.invert = false;
                        }
                    }
                    Key::Character(ref c) if pressed && c.eq_ignore_ascii_case("z") => {
                        if let Some(removed_stroke) = self.document.pop_last_stroke() {
                            self.mark_document_dirty();
                            self.tile_renderer.invalidate_bounds(removed_stroke.bounds);
                            for damage in self
                                .presenter
                                .stroke_damage_rects(&removed_stroke, &self.camera)
                            {
                                self.add_pending_tile_damage(damage);
                            }

                            if let Some(win) = &self.window {
                                win.request_redraw();
                            }
                        }
                    }
                    Key::Character(ref c) if c.eq_ignore_ascii_case("e") => {
                        self.interaction.inputs.erase = pressed;
                        if !pressed && matches!(&self.interaction.mode, InteractionMode::Erasing) {
                            self.interaction.mode = InteractionMode::Idle;
                        }
                    }
                    _ => {}
                }
            }
            WindowEvent::PointerButton {
                state,
                position,
                button,
                primary: true,
                ..
            } => {
                if self.command_bar.active {
                    return;
                }
                let is_primary_press = matches!(
                    button,
                    ButtonSource::Mouse(MouseButton::Left)
                        | ButtonSource::Touch { .. }
                        | ButtonSource::TabletTool { .. }
                );
                let is_middle_press = matches!(button, ButtonSource::Mouse(MouseButton::Middle));

                // The press that selected an overview location must not be
                // reinterpreted as a writing gesture after the mode transition.
                if self.overview_pointer_suppressed {
                    if state == ElementState::Released && is_primary_press {
                        self.overview_pointer_suppressed = false;
                        self.camera.update_cursor(position);
                    }
                    return;
                }

                if self.view_mode.is_overview() {
                    if state == ElementState::Pressed && is_primary_press {
                        self.overview_pointer_suppressed = true;
                        self.navigate_from_overview(position, event_loop);
                    }
                    return;
                }

                self.camera.update_cursor(position);
                match state {
                    ElementState::Pressed => {
                        let can_start_interaction =
                            matches!(&self.interaction.mode, InteractionMode::Idle);

                        if is_primary_press
                            && self.interaction.inputs.erase
                            && !self.interaction.inputs.space
                            && can_start_interaction
                        {
                            self.ensure_frame_current();
                            self.interaction.mode = InteractionMode::Erasing;
                            if self.erase_strokes_between(position, position) {
                                self.schedule_redraw();
                            }
                        } else if is_primary_press
                            && !self.interaction.inputs.space
                            && !self.interaction.inputs.erase
                            && can_start_interaction
                        {
                            self.ensure_frame_current();
                            self.interaction.mode = InteractionMode::Drawing {
                                points: vec![self.screen_to_world(position)],
                                rendered: 1,
                                color: self.interaction.stroke_color,
                            };
                        } else if (is_middle_press || is_primary_press) && can_start_interaction {
                            self.ensure_frame_current();
                            self.interaction.mode = InteractionMode::Panning {
                                origin: self.camera.pan,
                                pointer_origin: [position.x, position.y],
                                offset: [0, 0],
                            };
                        }
                    }
                    ElementState::Released
                        if is_primary_press
                            && matches!(&self.interaction.mode, InteractionMode::Erasing) =>
                    {
                        self.interaction.mode = InteractionMode::Idle;
                    }
                    ElementState::Released
                        if is_primary_press
                            && matches!(
                                &self.interaction.mode,
                                InteractionMode::Drawing { .. }
                            ) =>
                    {
                        let InteractionMode::Drawing { points, color, .. } =
                            std::mem::replace(&mut self.interaction.mode, InteractionMode::Idle)
                        else {
                            unreachable!("drawing interaction changed during commit");
                        };

                        let epsilon = (STROKE_SAMPLE_DISTANCE_PX * STROKE_SIMPLIFICATION_RATIO)
                            / self.camera.zoom;
                        let stroke = if self.interaction.inputs.shift {
                            let Some(&start) = points.first() else {
                                return;
                            };
                            let end = self.screen_to_world(position);
                            VectorStroke::from_raw_points(
                                &[start, end],
                                self.interaction.stroke_width,
                                color,
                                epsilon,
                            )
                        } else {
                            VectorStroke::from_raw_points(
                                &points,
                                self.interaction.stroke_width,
                                color,
                                epsilon,
                            )
                        };

                        // Append the committed path to already-rendered tiles;
                        // uncached raster tiles remain lazy.
                        let mut commit_damage = Vec::new();
                        let mut commit_succeeded = false;
                        if let Some(stroke) = stroke {
                            if let Some(path) = stroke.build_render_path() {
                                commit_damage = self.presenter.stroke_commit_damage_rects(
                                    &stroke,
                                    &points,
                                    &self.camera,
                                    self.interaction.stroke_width,
                                );
                                let (stroke_id, bounds) = self.document.append_stroke(stroke, path);
                                self.mark_document_dirty();
                                self.register_stroke_in_tiles(stroke_id, bounds);
                                commit_succeeded = true;
                            }
                        }

                        // Recompose the preview area from the final tile cache.
                        if commit_succeeded {
                            for damage in commit_damage {
                                self.composite_tiles_into_frame(damage);
                            }
                        } else {
                            self.rebuild_frame_from_tiles();
                        }

                        self.redraw_wanted = false;
                        if let Some(win) = &self.window {
                            win.request_redraw();
                        }
                    }
                    ElementState::Released
                        if matches!(&self.interaction.mode, InteractionMode::Panning { .. }) =>
                    {
                        // Commit the exact integer offset shown by the pan preview.
                        self.settle_pan_interaction();
                        self.tile_renderer.mark_frame_dirty();
                        self.redraw_wanted = false;
                        if let Some(win) = &self.window {
                            win.request_redraw();
                        }
                    }
                    _ => {}
                }
            }
            WindowEvent::PointerMoved {
                position,
                primary: true,
                ..
            } => {
                if self.command_bar.active {
                    return;
                }
                if self.overview_pointer_suppressed {
                    // The pointer may continue moving while the overview-selecting
                    // press is held. Track its screen position, but never draw,
                    // erase, or pan until the corresponding release is received.
                    self.camera.update_cursor(position);
                    return;
                }
                if self.view_mode.is_overview() {
                    // Track the pointer position without allowing any canvas
                    // interaction while the read-only overview is displayed.
                    self.camera.update_cursor(position);
                    return;
                }
                let previous_position = self.camera.cursor_screen;
                self.camera.update_cursor(position);

                let world_point = self.screen_to_world(position);
                let zoom = self.camera.zoom;
                let mut needs_redraw = false;
                let mut should_erase = false;

                match &mut self.interaction.mode {
                    InteractionMode::Drawing { points, .. } => {
                        let should_add_point = points.last().map_or(true, |last| {
                            let sample_dx = (world_point[0] - last[0]) * zoom;
                            let sample_dy = (world_point[1] - last[1]) * zoom;
                            let distance_squared = sample_dx * sample_dx + sample_dy * sample_dy;
                            distance_squared >= STROKE_SAMPLE_DISTANCE_PX.powi(2)
                        });
                        if should_add_point {
                            points.push(world_point);
                            needs_redraw = true;
                        }
                    }
                    InteractionMode::Panning {
                        pointer_origin,
                        offset,
                        ..
                    } => {
                        let new_offset = [
                            (position.x - pointer_origin[0]).round() as i32,
                            (position.y - pointer_origin[1]).round() as i32,
                        ];
                        if new_offset != *offset {
                            *offset = new_offset;
                            needs_redraw = true;
                        }
                    }
                    InteractionMode::Erasing => should_erase = true,
                    InteractionMode::Idle => {}
                }

                if should_erase {
                    needs_redraw |= self.erase_strokes_between(previous_position, position);
                }
                if needs_redraw {
                    self.schedule_redraw();
                }
            }
            // Writing view has a fixed 1.0x zoom. F toggles the temporary,
            // read-only full-document overview instead of arbitrary wheel zoom.
            WindowEvent::MouseWheel { .. } => {}
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Focused(false) => {
                // Focus changes can suppress release events. Reset held-key
                // bookkeeping; overview itself remains visible and read-only.
                self.close_command_bar();
                self.interaction.inputs = HeldInputs::default();
                self.overview_toggle_down = false;
                self.overview_pointer_suppressed = false;
                if !matches!(&self.interaction.mode, InteractionMode::Idle) {
                    self.settle_pan_interaction();
                    self.interaction.mode = InteractionMode::Idle;
                    self.tile_renderer.mark_frame_dirty();
                    self.redraw_wanted = false;
                    if let Some(win) = &self.window {
                        win.request_redraw();
                    }
                }
            }
            _ => {}
        }
    }
}
