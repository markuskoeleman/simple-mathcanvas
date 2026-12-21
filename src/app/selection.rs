use tiny_skia::PremultipliedColorU8;
use winit::dpi::PhysicalPosition;
use winit::event_loop::ActiveEventLoop;

use super::document::{EditRegion, VectorStroke};
use super::geometry::{ERASER_FLATNESS_PX, stroke_touched_by_eraser};
use super::{InteractionMode, MathCanvasApp, PixelRect, Presenter, STROKE_PALETTE};
use crate::app::camera::Camera;

const CLICK_DISTANCE_PX: f32 = 4.0;
const PICK_RADIUS_PX: f32 = 5.0;
const OUTLINE_PADDING: f32 = 2.0;
pub(super) const PRECISE_DAMAGE_STROKE_LIMIT: usize = 24;

type Outline = [Option<PixelRect>; 4];

#[derive(Default)]
pub(super) struct Selection {
    pub active: bool,
    ids: Vec<usize>,
    bounds: Option<[f32; 4]>,
    clipboard: Option<Clipboard>,
    pub outline: Outline,
}

struct Clipboard {
    strokes: Vec<VectorStroke>,
    anchor: [f32; 2],
}

impl Selection {
    pub(super) fn clear(&mut self) {
        self.ids = Vec::new();
        self.bounds = None;
    }

    fn add(&mut self, id: usize, bounds: [f32; 4]) {
        self.ids.push(id);
        include_bounds(&mut self.bounds, bounds);
    }
}

fn include_bounds(bounds: &mut Option<[f32; 4]>, [left, top, right, bottom]: [f32; 4]) {
    *bounds = Some(bounds.map_or(
        [left, top, right, bottom],
        |[min_x, min_y, max_x, max_y]| {
            [
                min_x.min(left),
                min_y.min(top),
                max_x.max(right),
                max_y.max(bottom),
            ]
        },
    ));
}

fn corners(a: [f32; 2], b: [f32; 2]) -> [f32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[0].max(b[0]),
        a[1].max(b[1]),
    ]
}

fn is_marquee(a: [f32; 2], b: [f32; 2]) -> bool {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    dx * dx + dy * dy >= CLICK_DISTANCE_PX * CLICK_DISTANCE_PX
}

fn drag_offset(origin: PhysicalPosition<f64>, end: PhysicalPosition<f64>) -> [f32; 2] {
    [
        (end.x - origin.x).round() as f32,
        (end.y - origin.y).round() as f32,
    ]
}

fn translate_bounds([left, top, right, bottom]: [f32; 4], [x, y]: [f32; 2]) -> [f32; 4] {
    [left + x, top + y, right + x, bottom + y]
}

// Large edits accumulate one clipped damage region in linear time. Small
// edits use narrow per-curve damage to keep disjoint or diagonal edits cheap.
pub(super) struct SelectionDamage {
    precise: bool,
    rects: Vec<PixelRect>,
    bounds: Option<[f32; 4]>,
}

impl SelectionDamage {
    pub(super) fn new(stroke_count: usize) -> Self {
        Self {
            precise: stroke_count <= PRECISE_DAMAGE_STROKE_LIMIT,
            rects: Vec::new(),
            bounds: None,
        }
    }

    pub(super) fn add(&mut self, stroke: &VectorStroke, presenter: &Presenter, camera: &Camera) {
        if self.precise {
            presenter.add_stroke_damage(stroke, camera, &mut self.rects);
        } else {
            include_bounds(&mut self.bounds, stroke.bounds);
        }
    }

    fn rects(
        self,
        presenter: &Presenter,
        camera: &Camera,
    ) -> impl Iterator<Item = PixelRect> + use<> {
        let combined = self.bounds.and_then(|[x0, y0, x1, y1]| {
            let (width, height) = presenter.frame_dimensions()?;
            let [x, y] = camera.pan.map(|coord| coord as f32);
            PixelRect::from_bounds(x0 + x, y0 + y, x1 + x, y1 + y, 2.0, width, height)
        });
        self.rects.into_iter().chain(combined)
    }
}

impl MathCanvasApp {
    pub(super) fn toggle_selection(&mut self, event_loop: &dyn ActiveEventLoop) {
        if !matches!(self.interaction.mode, InteractionMode::Idle) {
            return;
        }
        if self.selection.active {
            self.leave_selection(event_loop);
        } else {
            self.selection.active = true;
            if self.gap.active {
                self.leave_gap(event_loop);
            } else {
                self.update_brush_cursor(event_loop);
            }
        }
    }

    pub(super) fn leave_selection(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.selection.active = false;
        self.selection.clear();
        if matches!(
            self.interaction.mode,
            InteractionMode::Selecting { .. } | InteractionMode::MovingSelection { .. }
        ) {
            self.interaction.mode = InteractionMode::Idle;
        }
        if self.clear_selection_outline() {
            self.schedule_redraw();
        }
        self.update_brush_cursor(event_loop);
    }

    pub(super) fn clear_selection_outline(&mut self) -> bool {
        let outline = std::mem::take(&mut self.selection.outline);
        for rect in outline.into_iter().flatten() {
            self.composite_tiles_into_frame(rect);
        }
        outline.iter().any(Option::is_some)
    }

    pub(super) fn start_selection_gesture(&mut self, position: PhysicalPosition<f64>) {
        let origin = self.screen_to_world(position);
        let [x, y] = origin;
        let inside = self
            .selection
            .bounds
            .is_some_and(|[left, top, right, bottom]| {
                x >= left.floor() - OUTLINE_PADDING
                    && x <= right.ceil() + OUTLINE_PADDING
                    && y >= top.floor() - OUTLINE_PADDING
                    && y <= bottom.ceil() + OUTLINE_PADDING
            });
        self.interaction.mode = if inside {
            InteractionMode::MovingSelection { origin: position }
        } else {
            InteractionMode::Selecting { origin }
        };
    }

    pub(super) fn finish_selection_gesture(&mut self, position: PhysicalPosition<f64>) {
        match std::mem::take(&mut self.interaction.mode) {
            InteractionMode::Selecting { origin } => self.finish_selection(origin, position),
            InteractionMode::MovingSelection { origin } => {
                self.move_selection(drag_offset(origin, position));
                // A zero or rejected move can still have a displayed preview.
                self.schedule_redraw();
            }
            _ => unreachable!("expected an active selection gesture"),
        }
    }

    pub(super) fn finish_selection(&mut self, origin: [f32; 2], position: PhysicalPosition<f64>) {
        let end = self.screen_to_world(position);
        self.selection.ids.clear();
        self.selection.bounds = None;
        let selection = &mut self.selection;
        if is_marquee(origin, end) {
            let [x0, y0, x1, y1] = corners(origin, end);
            self.document
                .for_each_stroke_intersecting([x0, y0, x1, y1], |id, entry| {
                    let [left, top, right, bottom] = entry.stroke.bounds;
                    if left >= x0 && top >= y0 && right <= x1 && bottom <= y1 {
                        selection.add(id, entry.stroke.bounds);
                    }
                });
        } else {
            let [x, y] = end;
            let radius = PICK_RADIUS_PX;
            if let Some((id, bounds)) = self
                .document
                .pick_topmost_stroke([x - radius, y - radius, x + radius, y + radius], |stroke| {
                    stroke_touched_by_eraser(stroke, end, end, radius, ERASER_FLATNESS_PX)
                })
            {
                selection.add(id, bounds);
            }
        }
        self.schedule_redraw();
    }

    pub(super) fn draw_selection_outline(&mut self) {
        let Some((width, height)) = self.presenter.frame_dimensions() else {
            return;
        };
        let bounds = match self.interaction.mode {
            InteractionMode::Selecting { origin } => {
                let end = self.screen_to_world(self.camera.cursor_screen);
                if is_marquee(origin, end) {
                    Some(corners(origin, end))
                } else {
                    self.selection.bounds
                }
            }
            InteractionMode::MovingSelection { origin } => {
                let offset = drag_offset(origin, self.camera.cursor_screen);
                self.selection
                    .bounds
                    .map(|bounds| translate_bounds(bounds, offset))
            }
            _ => self.selection.bounds,
        };
        let outline = bounds.map_or([None; 4], |[left, top, right, bottom]| {
            let [x, y] = self.camera.pan.map(|coord| coord as f32);
            outline_strips(
                translate_bounds([left, top, right, bottom], [x, y]),
                width,
                height,
            )
        });

        if outline != self.selection.outline {
            self.clear_selection_outline();
            self.selection.outline = outline;
        } else if !self.presenter.has_damage() {
            return;
        }

        let color = PremultipliedColorU8::from_rgba(83, 200, 255, 255).unwrap();
        self.presenter.paint_overlay(outline, color);
    }

    pub(super) fn copy_selection(&mut self) {
        let Some([left, top, _, _]) = self.selection.bounds else {
            return;
        };
        let strokes = self
            .selection
            .ids
            .iter()
            .filter_map(|&id| self.document.stroke(id))
            .cloned()
            .collect();
        self.selection.clipboard = Some(Clipboard {
            strokes,
            anchor: [left, top],
        });
    }

    pub(super) fn cut_selection(&mut self) {
        self.copy_selection();
        self.delete_selection();
    }

    pub(super) fn delete_selection(&mut self) {
        let mut damage = SelectionDamage::new(self.selection.ids.len());
        for &id in &self.selection.ids {
            if let Some(stroke) = self.document.stroke(id) {
                damage.add(stroke, &self.presenter, &self.camera);
                self.tile_renderer.invalidate_bounds(stroke.bounds);
            }
        }
        let changed = self.document.delete_selected_strokes(&self.selection.ids);
        self.selection.clear();
        if changed {
            self.finish_selection_edit([damage]);
        }
    }

    pub(super) fn paste_selection(&mut self) {
        let Some(clipboard) = &self.selection.clipboard else {
            return;
        };
        let [x, y] = self.screen_to_world(self.camera.cursor_screen);
        let offset = [x - clipboard.anchor[0], y - clipboard.anchor[1]];
        let Some(strokes) = clipboard
            .strokes
            .iter()
            .map(|stroke| stroke.translated(offset))
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };

        let mut damage = SelectionDamage::new(strokes.len());
        let ids = self.document.paste_strokes(strokes);
        self.selection.ids.clear();
        self.selection.bounds = None;
        self.selection.ids.reserve(ids.len());
        for id in ids {
            let stroke = self
                .document
                .stroke(id)
                .expect("pasted stroke must be live");
            let bounds = stroke.bounds;
            damage.add(stroke, &self.presenter, &self.camera);
            self.selection.add(id, bounds);
            // Warm tiles can take the new strokes in draw order. Cold tiles
            // keep their vector paths lazy until the canvas exposes them.
            if self.tile_renderer.has_cached_tile_in_bounds(bounds) {
                self.register_stroke_in_tiles(id, bounds);
            }
        }
        self.finish_selection_edit([damage]);
    }

    pub(super) fn recolor_selection(&mut self, palette_index: usize) {
        let [r, g, b, _] = STROKE_PALETTE[palette_index];
        let mut damage = SelectionDamage::new(self.selection.ids.len());
        let presenter = &self.presenter;
        let camera = &self.camera;
        let renderer = &mut self.tile_renderer;
        if self
            .document
            .recolor_strokes(&self.selection.ids, [r, g, b], |stroke| {
                damage.add(stroke, presenter, camera);
                renderer.invalidate_bounds(stroke.bounds);
            })
        {
            self.finish_selection_edit([damage]);
        }
    }

    pub(super) fn move_selection(&mut self, offset: [f32; 2]) {
        let count = self.selection.ids.len();
        let mut source = SelectionDamage::new(count);
        let mut destination = SelectionDamage::new(count);
        let mut new_bounds = None;
        let renderer = &mut self.tile_renderer;
        let presenter = &self.presenter;
        let camera = &self.camera;
        if self
            .document
            .move_strokes(&self.selection.ids, offset, |before, after| {
                source.add(before, presenter, camera);
                destination.add(after, presenter, camera);
                renderer.invalidate_bounds(before.bounds);
                renderer.invalidate_bounds(after.bounds);
                include_bounds(&mut new_bounds, after.bounds);
            })
        {
            self.selection.bounds = new_bounds;
            self.finish_selection_edit([source, destination]);
        }
    }

    pub(super) fn apply_bulk_history(&mut self, redo: bool, stroke_count: usize) {
        let mut source = SelectionDamage::new(stroke_count);
        let mut destination = SelectionDamage::new(stroke_count);
        let renderer = &mut self.tile_renderer;
        let presenter = &self.presenter;
        let camera = &self.camera;
        let changed = self.document.apply_history(redo, |stroke, region| {
            let damage = match region {
                EditRegion::Source => &mut source,
                EditRegion::Destination => &mut destination,
            };
            damage.add(stroke, presenter, camera);
            renderer.invalidate_bounds(stroke.bounds);
        });
        if changed {
            self.gap.invalidate_cut_check();
            if self.selection.active {
                self.selection.clear();
            }
            self.finish_selection_edit([source, destination]);
        }
    }

    pub(super) fn finish_selection_edit(
        &mut self,
        damages: impl IntoIterator<Item = SelectionDamage>,
    ) {
        self.mark_document_dirty();
        for damage in damages {
            for rect in damage.rects(&self.presenter, &self.camera) {
                self.tile_renderer.add_frame_damage(rect);
            }
        }
        self.schedule_redraw();
    }
}

fn outline_strips([left, top, right, bottom]: [f32; 4], width: u32, height: u32) -> Outline {
    let x0 = left.floor() - OUTLINE_PADDING;
    let y0 = top.floor() - OUTLINE_PADDING;
    let x1 = right.ceil() + OUTLINE_PADDING;
    let y1 = bottom.ceil() + OUTLINE_PADDING;
    // Clip the individual edges so an offscreen edge does not appear at the
    // viewport boundary. Only the perimeter is drawn and marked as damaged.
    [
        PixelRect::from_bounds(x0, y0, x1, y0 + 1.0, 0.0, width, height),
        PixelRect::from_bounds(x0, y1 - 1.0, x1, y1, 0.0, width, height),
        PixelRect::from_bounds(x0, y0 + 1.0, x0 + 1.0, y1 - 1.0, 0.0, width, height),
        PixelRect::from_bounds(x1 - 1.0, y0 + 1.0, x1, y1 - 1.0, 0.0, width, height),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::document::Document;

    fn append(app: &mut MathCanvasApp, x: f32, y: f32, color: [u8; 4]) -> usize {
        let stroke =
            VectorStroke::from_raw_points(&[[x, y], [x + 12.0, y]], 2.2, color, 1.0).unwrap();
        let path = stroke.build_render_path().unwrap();
        app.document.append_stroke(stroke, path).0
    }

    fn app_with_selection() -> MathCanvasApp {
        let mut app = MathCanvasApp::default();
        app.selection.active = true;
        app.presenter.set_frame_size(260, 200);
        app.tile_renderer.mark_frame_dirty();
        app
    }

    #[test]
    fn click_picks_topmost_and_rectangle_requires_containment() {
        let mut app = app_with_selection();
        let first = append(&mut app, 248.0, 100.0, [255; 4]);
        let second = append(&mut app, 248.0, 100.0, [0, 100, 255, 255]);
        append(&mut app, 251.0, 140.0, [255; 4]);

        app.finish_selection([255.0, 100.0], PhysicalPosition::new(255.0, 100.0));
        assert_eq!(app.selection.ids, [second]);

        app.finish_selection([280.0, 141.0], PhysicalPosition::new(240.0, 85.0));
        assert_eq!(app.selection.ids, [first, second]);

        app.finish_selection([230.0, 80.0], PhysicalPosition::new(230.0, 80.0));
        assert!(app.selection.ids.is_empty());
    }

    #[test]
    fn copy_paste_delete_and_recolor_are_grouped_and_saveable() {
        let mut app = app_with_selection();
        let first = append(&mut app, 30.0, 30.0, [220, 100, 50, 180]);
        let second = append(&mut app, 50.0, 45.0, [180, 90, 160, 255]);
        app.finish_selection([15.0, 15.0], PhysicalPosition::new(75.0, 60.0));
        let [left, top, _, _] = app.selection.bounds.unwrap();
        app.copy_selection();

        let path = app.document.stroke_render_data(first).unwrap().1 as *const _;
        app.recolor_selection(3);
        assert_eq!(
            app.document.stroke(first).unwrap().color,
            [232, 220, 80, 180]
        );
        assert_eq!(
            app.document.stroke(second).unwrap().color,
            [232, 220, 80, 255]
        );
        assert_eq!(
            app.document.stroke_render_data(first).unwrap().1 as *const _,
            path
        );

        app.camera.cursor_screen = PhysicalPosition::new(100.0, 120.0);
        app.paste_selection();
        let [copy1, copy2] = app.selection.ids[..] else {
            panic!("expected two pasted strokes")
        };
        assert_eq!(
            app.document.stroke(copy1).unwrap().start,
            [30.0 + (100.0 - left), 30.0 + (120.0 - top)]
        );
        assert_eq!(
            app.document.stroke(copy2).unwrap().color,
            [180, 90, 160, 255]
        );
        assert_eq!(app.selection.bounds.unwrap()[..2], [100.0, 120.0]);

        let bytes = app.document.serialize_for_save([0.0; 2]).unwrap();
        let (loaded, _) = Document::deserialize_from_bytes(&bytes).unwrap();
        assert_eq!(loaded.live_entries().count(), 4);
        assert_eq!(loaded.stroke(copy1).unwrap().color, [220, 100, 50, 180]);

        app.delete_selection();
        assert_eq!(app.document.live_entries().count(), 2);
        app.apply_history(false);
        assert_eq!(app.document.live_entries().count(), 4);
        app.apply_history(false);
        assert_eq!(app.document.live_entries().count(), 2);
        app.apply_history(false);
        assert_eq!(
            app.document.stroke(first).unwrap().color,
            [220, 100, 50, 180]
        );
        app.apply_history(true);
        assert_eq!(
            app.document.stroke(first).unwrap().color,
            [232, 220, 80, 180]
        );
        app.apply_history(true);
        assert_eq!(app.document.live_entries().count(), 4);
        app.apply_history(true);
        assert_eq!(app.document.live_entries().count(), 2);
    }

    #[test]
    fn cut_can_be_pasted_and_undone_as_a_group() {
        let mut app = app_with_selection();
        let first = append(&mut app, 30.0, 30.0, [220, 100, 50, 180]);
        let second = append(&mut app, 50.0, 45.0, [180, 90, 160, 255]);
        app.finish_selection([15.0, 15.0], PhysicalPosition::new(75.0, 60.0));

        app.cut_selection();
        assert!(app.selection.ids.is_empty());
        assert_eq!(app.document.live_entries().count(), 0);

        app.cut_selection();
        app.camera.cursor_screen = PhysicalPosition::new(100.0, 120.0);
        app.paste_selection();
        assert_eq!(app.selection.bounds.unwrap()[..2], [100.0, 120.0]);
        let colors: Vec<_> = app
            .document
            .live_entries()
            .map(|entry| entry.stroke.color)
            .collect();
        assert_eq!(colors, [[220, 100, 50, 180], [180, 90, 160, 255]]);

        app.apply_history(false);
        assert_eq!(app.document.live_entries().count(), 0);
        app.apply_history(false);
        assert_eq!(app.document.stroke(first).unwrap().start, [30.0, 30.0]);
        assert_eq!(app.document.stroke(second).unwrap().start, [50.0, 45.0]);
    }

    #[test]
    fn clearing_and_panning_remove_the_overlay_pixels() {
        let mut app = app_with_selection();
        append(&mut app, 24.0, 35.0, [255; 4]);
        app.redraw();
        let baseline = app.presenter.frame().unwrap().data().to_vec();

        app.finish_selection([30.0, 35.0], PhysicalPosition::new(30.0, 35.0));
        app.redraw();
        assert!(app.presenter.frame().unwrap().data() != baseline);
        assert!(app.clear_selection_outline());
        assert_eq!(app.presenter.frame().unwrap().data(), baseline);

        app.interaction.mode = InteractionMode::Panning {
            origin: app.camera.pan,
            pointer_origin: [10.0, 10.0],
            offset: [15, 20],
        };
        app.redraw();
        assert_eq!(app.presenter.frame().unwrap().data(), baseline);
        app.settle_pan_interaction();
        app.tile_renderer.mark_frame_dirty();
        app.redraw();
        assert!(app.selection.outline.iter().any(Option::is_some));
        app.clear_selection_outline();

        // A fresh render uses exactly the same pixels as the restored frame.
        let restored = app.presenter.frame().unwrap().data().to_vec();
        app.selection.active = false;
        app.tile_renderer.mark_frame_dirty();
        app.redraw();
        assert_eq!(app.presenter.frame().unwrap().data(), restored);
    }

    #[test]
    fn paste_into_a_warm_tile_matches_a_fresh_rasterization() {
        let mut app = app_with_selection();
        append(&mut app, 24.0, 35.0, [216, 80, 48, 180]);
        append(&mut app, 70.0, 35.0, [32, 180, 90, 180]);
        app.redraw();

        app.finish_selection([29.0, 35.0], PhysicalPosition::new(29.0, 35.0));
        app.copy_selection();
        app.camera.cursor_screen = PhysicalPosition::new(65.0, 30.0);
        app.paste_selection();
        app.redraw();
        app.clear_selection_outline();
        let incremental = app.presenter.frame().unwrap().data().to_vec();

        app.selection.active = false;
        app.tile_renderer = Default::default();
        app.tile_renderer.mark_frame_dirty();
        app.redraw();
        assert_eq!(app.presenter.frame().unwrap().data(), incremental);
    }

    #[test]
    fn dragging_moves_only_the_outline_and_undo_restores_exact_geometry() {
        let mut app = app_with_selection();
        app.presenter.set_frame_size(900, 200);
        let first = append(&mut app, 24.1, 35.0, [216, 80, 48, 180]);
        let second = append(&mut app, 625.0, 35.0, [32, 180, 90, 180]);
        let before = app.document.serialize_for_save([0.0; 2]).unwrap();
        app.redraw();
        let original_pixel = app.presenter.frame().unwrap().pixel(29, 35);
        let origin = PhysicalPosition::new(29.0, 35.0);
        app.finish_selection([29.0, 35.0], origin);
        assert_eq!(app.selection.ids, [first]);

        app.start_selection_gesture(origin);
        assert!(matches!(
            app.interaction.mode,
            InteractionMode::MovingSelection { .. }
        ));
        let end = PhysicalPosition::new(629.2, 35.0);
        app.camera.update_cursor(end);
        app.redraw();
        assert_eq!(app.document.serialize_for_save([0.0; 2]).unwrap(), before);
        assert_eq!(app.presenter.frame().unwrap().pixel(29, 35), original_pixel);
        assert!(
            app.selection
                .outline
                .iter()
                .flatten()
                .all(|edge| edge.x0 > 600)
        );

        app.finish_selection_gesture(end);
        app.redraw();
        assert_eq!(app.selection.ids, [first]);
        assert_eq!(
            app.document.stroke(first).unwrap().start,
            [24.1 + 600.0, 35.0]
        );
        assert_eq!(app.document.stroke(second).unwrap().start, [625.0, 35.0]);
        assert_ne!(app.presenter.frame().unwrap().pixel(29, 35), original_pixel);

        app.clear_selection_outline();
        let moved_frame = app.presenter.frame().unwrap().data().to_vec();
        let moved = app.document.serialize_for_save([0.0; 2]).unwrap();
        app.apply_history(false);
        app.redraw();
        assert_eq!(app.document.serialize_for_save([0.0; 2]).unwrap(), before);
        assert_eq!(app.presenter.frame().unwrap().pixel(29, 35), original_pixel);
        app.apply_history(true);
        app.redraw();
        assert_eq!(app.document.serialize_for_save([0.0; 2]).unwrap(), moved);
        assert_eq!(app.presenter.frame().unwrap().data(), moved_frame);

        app.tile_renderer = Default::default();
        app.tile_renderer.mark_frame_dirty();
        app.redraw();
        assert_eq!(app.presenter.frame().unwrap().data(), moved_frame);
    }

    #[test]
    fn bulk_delete_and_undo_keep_the_spatial_index_current() {
        let mut app = app_with_selection();
        for n in 0..100 {
            append(
                &mut app,
                20.0 + (n % 10) as f32 * 15.0,
                20.0 + (n / 10) as f32 * 15.0,
                [255; 4],
            );
        }
        let start = [4.0, 4.0];
        let end = PhysicalPosition::new(190.0, 190.0);
        app.finish_selection(start, end);
        assert_eq!(app.selection.ids.len(), 100);
        app.copy_selection();
        app.camera.cursor_screen = PhysicalPosition::new(280.0, 0.0);
        app.paste_selection();
        assert_eq!(app.document.live_entries().count(), 200);
        app.apply_history(false);
        assert_eq!(app.document.live_entries().count(), 100);
        app.apply_history(true);
        assert_eq!(app.document.live_entries().count(), 200);
        app.apply_history(false);

        app.finish_selection(start, end);
        app.delete_selection();
        app.finish_selection(start, end);
        assert!(app.selection.ids.is_empty());
        app.apply_history(false);
        app.finish_selection(start, end);
        assert_eq!(app.selection.ids.len(), 100);
        app.apply_history(true);
        app.finish_selection(start, end);
        assert!(app.selection.ids.is_empty());
    }
}
