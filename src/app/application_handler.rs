use std::num::NonZeroU32;
use std::rc::Rc;
use std::time::Instant;

use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::event::{
    ButtonSource, ElementState, Ime, KeyEvent, MouseButton, PointerKind, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowAttributes, WindowId};

use super::MathCanvasApp;
use super::document::VectorStroke;
use super::geometry::{STROKE_SAMPLE_DISTANCE_PX, STROKE_SIMPLIFICATION_RATIO};
use super::interaction::{HeldInputs, InteractionMode};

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
            if self.selection.active {
                self.selection.outline = [None; 4];
            }
            if self.gap.active {
                self.gap.outline = [None; 4];
            }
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
                    if self.selection.active {
                        self.selection.outline = [None; 4];
                    }
                    if self.gap.active {
                        self.gap.outline = [None; 4];
                    }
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
                let shift = modifiers.state().shift_key();
                let shift_changed = self.interaction.inputs.shift != shift;
                self.interaction.inputs.shift = shift;
                self.interaction.inputs.control = modifiers.state().control_key();
                if shift_changed
                    && matches!(&self.interaction.mode, InteractionMode::Drawing { .. })
                {
                    self.schedule_redraw();
                }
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
                        repeat,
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
                    if pressed {
                        if self.view_mode.is_overview() {
                            self.exit_overview(event_loop);
                        } else if self.gap.active {
                            self.leave_gap(event_loop);
                        } else if self.selection.active {
                            self.leave_selection(event_loop);
                        }
                    }
                    return;
                }

                // Overview is read-only: ignore every application shortcut other
                // than F/Escape. Window lifecycle and redraw events still work.
                if self.view_mode.is_overview() {
                    return;
                }

                match logical_key {
                    Key::Named(
                        key @ (NamedKey::ArrowLeft
                        | NamedKey::ArrowRight
                        | NamedKey::ArrowUp
                        | NamedKey::ArrowDown),
                    ) if pressed
                        && !repeat
                        && self.selection.active
                        && matches!(self.interaction.mode, InteractionMode::Idle) =>
                    {
                        let offset = match key {
                            NamedKey::ArrowLeft => [-1.0, 0.0],
                            NamedKey::ArrowRight => [1.0, 0.0],
                            NamedKey::ArrowUp => [0.0, -1.0],
                            NamedKey::ArrowDown => [0.0, 1.0],
                            _ => unreachable!(),
                        };
                        self.move_selection(offset);
                    }
                    Key::Character(ref c)
                        if pressed
                            && !repeat
                            && !self.interaction.inputs.control
                            && !self.interaction.inputs.shift
                            && c.eq_ignore_ascii_case("r")
                            && matches!(self.interaction.mode, InteractionMode::Idle) =>
                    {
                        self.toggle_print_guide();
                        if self.show_print_guide && self.gap.active {
                            self.leave_gap(event_loop);
                        }
                    }
                    Key::Character(ref c)
                        if pressed
                            && !repeat
                            && !self.interaction.inputs.shift
                            && c.eq_ignore_ascii_case("g") =>
                    {
                        self.toggle_gap(event_loop);
                    }
                    Key::Character(ref c) if pressed && !repeat && c.eq_ignore_ascii_case("s") => {
                        self.toggle_selection(event_loop);
                    }
                    Key::Character(ref c)
                        if pressed
                            && self.selection.active
                            && matches!(
                                c.as_str(),
                                "y" | "Y" | "x" | "X" | "d" | "D" | "p" | "P"
                            ) =>
                    {
                        if !repeat && matches!(self.interaction.mode, InteractionMode::Idle) {
                            match c.as_bytes()[0].to_ascii_lowercase() {
                                b'y' => self.copy_selection(),
                                b'x' => self.cut_selection(),
                                b'd' => self.delete_selection(),
                                b'p' => self.paste_selection(),
                                _ => unreachable!(),
                            }
                        }
                    }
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
                        if self.selection.active {
                            if !repeat && matches!(self.interaction.mode, InteractionMode::Idle) {
                                self.recolor_selection(palette_index);
                            }
                        } else {
                            self.select_stroke_color(palette_index, event_loop);
                        }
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
                        // Preserve the existing plain-Z undo shortcut. Shift+Z redoes.
                        let redo = self.interaction.inputs.shift;
                        self.apply_history(redo);
                    }
                    Key::Character(ref c) if c.eq_ignore_ascii_case("e") => {
                        self.interaction.inputs.erase = pressed;
                        if !pressed && matches!(&self.interaction.mode, InteractionMode::Erasing) {
                            self.document.finish_erase();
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

                        if self.gap.active
                            && is_primary_press
                            && !self.interaction.inputs.space
                            && can_start_interaction
                        {
                            self.start_gap_gesture(position);
                        } else if self.selection.active
                            && is_primary_press
                            && !self.interaction.inputs.space
                            && can_start_interaction
                        {
                            self.start_selection_gesture(position);
                        } else if is_primary_press
                            && self.interaction.inputs.erase
                            && !self.interaction.inputs.space
                            && can_start_interaction
                        {
                            self.ensure_frame_current();
                            self.document.begin_erase();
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
                            self.straight_line_preview_damage.clear();
                            self.drawing_preview_is_straight = self.interaction.inputs.shift;
                            if self.interaction.inputs.shift {
                                // Show the initial straight-line point immediately,
                                // even before the pointer has moved.
                                self.schedule_redraw();
                            }
                        } else if (is_middle_press || is_primary_press) && can_start_interaction {
                            self.ensure_frame_current();
                            if (self.selection.active && self.clear_selection_outline())
                                || (self.gap.active && self.clear_gap_outline())
                            {
                                self.schedule_redraw();
                            }
                            self.interaction.mode = InteractionMode::Panning {
                                origin: self.camera.pan,
                                pointer_origin: [position.x, position.y],
                                offset: [0, 0],
                            };
                        }
                    }
                    ElementState::Released
                        if is_primary_press
                            && matches!(self.interaction.mode, InteractionMode::Spacing(_)) =>
                    {
                        self.finish_gap_gesture(position);
                    }
                    ElementState::Released
                        if is_primary_press
                            && matches!(
                                &self.interaction.mode,
                                InteractionMode::Selecting { .. }
                                    | InteractionMode::MovingSelection { .. }
                            ) =>
                    {
                        self.finish_selection_gesture(position);
                    }
                    ElementState::Released
                        if is_primary_press
                            && matches!(&self.interaction.mode, InteractionMode::Erasing) =>
                    {
                        self.document.finish_erase();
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
                                // A Shift-constrained stroke never paints the sampled
                                // freehand preview. Its temporary line damage is tracked
                                // separately in `straight_line_preview_damage`, so avoid
                                // calculating damage for every sampled point here.
                                let preview_points: &[[f32; 2]] = if self.interaction.inputs.shift {
                                    &[]
                                } else {
                                    &points
                                };
                                commit_damage = self.presenter.stroke_commit_damage_rects(
                                    &stroke,
                                    preview_points,
                                    &self.camera,
                                    self.interaction.stroke_width,
                                );
                                let (stroke_id, bounds) = self.document.append_stroke(stroke, path);
                                self.mark_document_dirty();
                                self.register_stroke_in_tiles(stroke_id, bounds);
                                commit_succeeded = true;
                            }
                        }

                        // Include any temporary straight-line preview pixels so
                        // the final tile contents replace the preview completely.
                        commit_damage.append(&mut self.straight_line_preview_damage);
                        self.drawing_preview_is_straight = false;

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
                let shift_held = self.interaction.inputs.shift;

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
                        // The straight preview follows the actual pointer, not
                        // the sampled freehand points, so redraw even below the
                        // normal stroke-sampling distance.
                        needs_redraw |= shift_held;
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
                    InteractionMode::Selecting { .. }
                    | InteractionMode::MovingSelection { .. }
                    | InteractionMode::Spacing(_) => needs_redraw = position != previous_position,
                    InteractionMode::Erasing => should_erase = true,
                    InteractionMode::Idle => {
                        needs_redraw = self.gap.active && position != previous_position;
                    }
                }

                if should_erase {
                    needs_redraw |= self.erase_strokes_between(previous_position, position);
                }
                if needs_redraw {
                    self.schedule_redraw();
                }
            }
            WindowEvent::PointerLeft {
                primary: true,
                kind: PointerKind::Touch(_) | PointerKind::TabletTool(_),
                ..
            } if matches!(
                self.interaction.mode,
                InteractionMode::Selecting { .. }
                    | InteractionMode::MovingSelection { .. }
                    | InteractionMode::Spacing(_)
            ) =>
            {
                self.interaction.mode = InteractionMode::Idle;
                self.schedule_redraw();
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
