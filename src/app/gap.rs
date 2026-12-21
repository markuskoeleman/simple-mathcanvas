use tiny_skia::PremultipliedColorU8;
use winit::dpi::PhysicalPosition;
use winit::event_loop::ActiveEventLoop;

use super::document::EditRegion;
use super::presenter::{GUIDE_WIDTH, PrintGuide};
use super::selection::SelectionDamage;
use super::{InteractionMode, MathCanvasApp, PixelRect};

const HANDLE_GRAB_PX: f32 = 6.0;
const HANDLE_HEIGHT_PX: f32 = 16.0;
const HANDLE_WIDTH_PX: f32 = 3.0;
const MIN_SPAN_PX: f32 = 24.0;

pub(crate) enum GapGesture {
    Resize { edge: usize, grab_offset: f32 },
    Insert { cut: f32, ids: Option<Vec<usize>> },
}

#[derive(Default)]
pub(super) struct GapTool {
    pub active: bool,
    span: Option<[f32; 2]>,
    checked_cut: Option<([f32; 2], f32, bool)>,
    pub outline: [Option<PixelRect>; 4],
    outline_blocked: bool,
}

impl GapTool {
    pub(super) fn invalidate_cut_check(&mut self) {
        self.checked_cut = None;
    }
}

fn resized_span(mut span: [f32; 2], edge: usize, x: f32) -> [f32; 2] {
    span[edge] = if edge == 0 {
        x.min(span[1] - MIN_SPAN_PX)
    } else {
        x.max(span[0] + MIN_SPAN_PX)
    };
    span
}

impl MathCanvasApp {
    pub(super) fn toggle_gap(&mut self, event_loop: &dyn ActiveEventLoop) {
        if !matches!(self.interaction.mode, InteractionMode::Idle) {
            return;
        }
        if self.gap.active {
            self.leave_gap(event_loop);
            return;
        }

        if self.show_print_guide {
            if self.selection.active {
                self.leave_selection(event_loop);
            }
            self.insert_page();
            return;
        }

        if self.gap.span.is_none() {
            let Some((width, _)) = self.presenter.frame_dimensions() else {
                return;
            };
            let left = -(self.camera.pan[0] as f32);
            self.gap.span = Some([left, left + width as f32]);
            self.gap.invalidate_cut_check();
        }
        self.gap.active = true;
        if self.selection.active {
            self.leave_selection(event_loop);
        } else {
            self.update_brush_cursor(event_loop);
        }
        self.schedule_redraw();
    }

    pub(super) fn leave_gap(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.gap.active = false;
        self.gap.invalidate_cut_check();
        if matches!(self.interaction.mode, InteractionMode::Spacing(_)) {
            self.interaction.mode = InteractionMode::Idle;
        }
        if self.clear_gap_outline() {
            self.schedule_redraw();
        }
        self.update_brush_cursor(event_loop);
    }

    pub(super) fn clear_gap_outline(&mut self) -> bool {
        let outline = std::mem::take(&mut self.gap.outline);
        for rect in outline.into_iter().flatten() {
            self.composite_tiles_into_frame(rect);
        }
        outline.iter().any(Option::is_some)
    }

    pub(super) fn start_gap_gesture(&mut self, position: PhysicalPosition<f64>) {
        let Some(span @ [left, right]) = self.gap.span else {
            return;
        };
        let [x, y] = self.screen_to_world(position);
        let edge = usize::from((x - right).abs() < (x - left).abs());
        if (x - span[edge]).abs() <= HANDLE_GRAB_PX {
            self.interaction.mode = InteractionMode::Spacing(GapGesture::Resize {
                edge,
                grab_offset: span[edge] - x,
            });
        } else if x >= left && x <= right {
            let cut = y.round();
            let ids = if self.gap.checked_cut == Some((span, cut, true)) {
                None
            } else {
                self.document.strokes_below_gap(span, cut)
            };
            self.gap.checked_cut = Some((span, cut, ids.is_none()));
            self.interaction.mode = InteractionMode::Spacing(GapGesture::Insert { cut, ids });
        }
        self.schedule_redraw();
    }

    pub(super) fn finish_gap_gesture(&mut self, position: PhysicalPosition<f64>) {
        let InteractionMode::Spacing(gesture) = std::mem::take(&mut self.interaction.mode) else {
            unreachable!("expected a space insertion gesture");
        };
        let [x, y] = self.screen_to_world(position);
        match gesture {
            GapGesture::Resize { edge, grab_offset } => {
                self.gap.span = self
                    .gap
                    .span
                    .map(|span| resized_span(span, edge, x + grab_offset));
                self.gap.invalidate_cut_check();
            }
            GapGesture::Insert {
                cut,
                ids: Some(ids),
            } if y.round() > cut => {
                self.insert_gap(ids, y.round() - cut);
            }
            GapGesture::Insert { .. } => {}
        }
        self.schedule_redraw();
    }

    fn insert_page(&mut self) {
        let y = self.screen_to_world(self.camera.cursor_screen)[1];
        let [top, bottom] = PrintGuide::page_bounds(y.floor() as i64);
        let span = [0.0, GUIDE_WIDTH as f32];
        if let Some(ids) = self.document.strokes_below_gap(span, top as f32) {
            self.insert_gap(ids, (bottom - top) as f32);
        }
    }

    fn insert_gap(&mut self, ids: Vec<usize>, dy: f32) {
        let mut source = SelectionDamage::new(ids.len());
        let mut destination = SelectionDamage::new(ids.len());
        let renderer = &mut self.tile_renderer;
        let presenter = &self.presenter;
        let camera = &self.camera;
        if self.document.insert_space(ids, dy, |stroke, region| {
            let damage = match region {
                EditRegion::Source => &mut source,
                EditRegion::Destination => &mut destination,
            };
            damage.add(stroke, presenter, camera);
            renderer.invalidate_bounds(stroke.bounds);
        }) {
            self.gap.invalidate_cut_check();
            self.finish_selection_edit([source, destination]);
        }
    }

    pub(super) fn draw_gap_outline(&mut self) {
        let (Some((width, height)), Some(mut span)) =
            (self.presenter.frame_dimensions(), self.gap.span)
        else {
            return;
        };
        let [x, y] = self.screen_to_world(self.camera.cursor_screen);
        let (cut, bottom, blocked) = match &self.interaction.mode {
            InteractionMode::Spacing(GapGesture::Resize { edge, grab_offset }) => {
                span = resized_span(span, *edge, x + grab_offset);
                let cut = y.round();
                (cut, cut, false)
            }
            InteractionMode::Spacing(GapGesture::Insert { cut, ids }) => {
                (*cut, y.round().max(*cut), ids.is_none())
            }
            _ => {
                let cut = y.round();
                let blocked = match self.gap.checked_cut {
                    Some((checked_span, checked_y, blocked))
                        if checked_span == span && checked_y == cut =>
                    {
                        blocked
                    }
                    _ => {
                        let blocked = self.document.gap_is_crossed(span, cut);
                        self.gap.checked_cut = Some((span, cut, blocked));
                        blocked
                    }
                };
                (cut, cut, blocked)
            }
        };
        let [dx, dy] = self.camera.pan.map(|value| value as f32);
        let outline = outline_strips(span.map(|x| x + dx), cut + dy, bottom + dy, width, height);

        if outline == self.gap.outline
            && blocked == self.gap.outline_blocked
            && !self.presenter.has_damage()
        {
            return;
        }
        if outline != self.gap.outline {
            // The cutoff and its handles stay fixed while the bottom guide
            // follows the pointer. Restore only strips whose pixels moved.
            let previous = std::mem::replace(&mut self.gap.outline, outline);
            for (old, new) in previous.into_iter().zip(outline) {
                if old != new {
                    if let Some(old) = old {
                        self.composite_tiles_into_frame(old);
                    }
                }
            }
        }
        self.gap.outline_blocked = blocked;
        let [r, g, b] = if blocked {
            [255, 100, 92]
        } else {
            [83, 200, 255]
        };
        let color = PremultipliedColorU8::from_rgba(r, g, b, 255).unwrap();
        self.presenter.paint_overlay(outline, color);
    }
}

fn outline_strips(
    [left, right]: [f32; 2],
    cut: f32,
    bottom: f32,
    width: u32,
    height: u32,
) -> [Option<PixelRect>; 4] {
    let rect = |x0, y0, x1, y1| PixelRect::from_bounds(x0, y0, x1, y1, 0.0, width, height);
    let half_handle = HANDLE_HEIGHT_PX * 0.5;
    [
        rect(left, cut, right, cut + 1.0),
        (bottom > cut)
            .then(|| rect(left, bottom, right, bottom + 1.0))
            .flatten(),
        rect(
            left,
            cut - half_handle,
            left + HANDLE_WIDTH_PX,
            cut + half_handle,
        ),
        rect(
            right - HANDLE_WIDTH_PX,
            cut - half_handle,
            right,
            cut + half_handle,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::document::VectorStroke;

    fn append(app: &mut MathCanvasApp, x: f32, y: f32) -> usize {
        let stroke =
            VectorStroke::from_raw_points(&[[x, y], [x + 20.0, y + 1.0]], 2.2, [255; 4], 1.0)
                .unwrap();
        let path = stroke.build_render_path().unwrap();
        app.document.append_stroke(stroke, path).0
    }

    fn gap_app() -> MathCanvasApp {
        let mut app = MathCanvasApp::default();
        app.presenter.set_frame_size(240, 460);
        app.gap.active = true;
        app.gap.span = Some([15.0, 210.0]);
        app.tile_renderer.mark_frame_dirty();
        app
    }

    #[test]
    fn page_insertion_uses_rulers_and_the_page_under_the_pointer() {
        let mut app = gap_app();
        app.camera.pan_by(0, -2300);
        app.camera.update_cursor(PhysicalPosition::new(80.0, 33.0));
        let above = append(&mut app, 50.0, 2300.0);
        let inside = append(&mut app, 1400.0, 2400.0);
        let outside = append(&mut app, 1700.0, 2500.0);
        app.insert_page();
        assert_eq!(app.document.stroke(above).unwrap().start[1], 2300.0);
        assert_eq!(app.document.stroke(inside).unwrap().start[1], 4732.0);
        assert_eq!(app.document.stroke(outside).unwrap().start[1], 2500.0);
        app.apply_history(false);
        assert_eq!(app.document.stroke(inside).unwrap().start[1], 2400.0);
        assert_eq!(PrintGuide::page_bounds(-1), [-2333, 0]);
        assert_eq!(PrintGuide::page_bounds(4665), [4665, 6998]);
    }

    #[test]
    fn preview_leaves_strokes_in_place_and_drop_is_one_edit() {
        let mut app = gap_app();
        let first = append(&mut app, 50.0, 100.25);
        let outside = append(&mut app, 215.0, 240.0);
        let last = append(&mut app, 70.0, 260.5);
        let before = app.document.serialize_for_save([0.0; 2]).unwrap();

        let start = PhysicalPosition::new(80.0, 150.0);
        app.camera.update_cursor(start);
        app.start_gap_gesture(start);
        let drop = PhysicalPosition::new(80.0, 220.0);
        app.camera.update_cursor(drop);
        app.redraw();
        assert_eq!(app.document.serialize_for_save([0.0; 2]).unwrap(), before);
        assert_eq!(app.gap.outline[0].unwrap().y0, 150);
        assert_eq!(app.gap.outline[1].unwrap().y0, 220);

        app.finish_gap_gesture(drop);
        app.redraw();
        assert_eq!(app.document.stroke(first).unwrap().start[1], 100.25);
        assert_eq!(app.document.stroke(outside).unwrap().start[1], 240.0);
        assert_eq!(app.document.stroke(last).unwrap().start[1], 330.5);
        let after = app.document.serialize_for_save([0.0; 2]).unwrap();

        app.clear_gap_outline();
        let incremental = app.presenter.frame().unwrap().data().to_vec();
        app.gap.active = false;
        app.tile_renderer = Default::default();
        app.tile_renderer.mark_frame_dirty();
        app.redraw();
        assert_eq!(app.presenter.frame().unwrap().data(), incremental);

        app.apply_history(false);
        app.redraw();
        assert_eq!(app.document.serialize_for_save([0.0; 2]).unwrap(), before);
        app.apply_history(true);
        app.redraw();
        assert_eq!(app.document.serialize_for_save([0.0; 2]).unwrap(), after);
    }

    #[test]
    fn edges_resize_without_moving_strokes_and_stay_fixed_when_panning() {
        let mut app = gap_app();
        let stroke = append(&mut app, 110.0, 230.0);
        let handle = PhysicalPosition::new(17.0, 140.0);
        app.start_gap_gesture(handle);
        assert!(matches!(
            app.interaction.mode,
            InteractionMode::Spacing(GapGesture::Resize { edge: 0, .. })
        ));
        app.finish_gap_gesture(PhysicalPosition::new(52.0, 140.0));
        assert_eq!(app.gap.span, Some([50.0, 210.0]));
        assert_eq!(app.document.stroke(stroke).unwrap().start, [110.0, 230.0]);

        app.camera.pan_by(-25, 0);
        app.tile_renderer.mark_frame_dirty();
        app.camera.update_cursor(handle);
        app.redraw();
        assert_eq!(app.gap.span, Some([50.0, 210.0]));
        assert_eq!(app.gap.outline[0].unwrap().x0, 25);
        assert_eq!(app.gap.outline[0].unwrap().x1, 185);
    }

    #[test]
    fn a_side_crossing_below_the_viewport_blocks_the_drop() {
        let mut app = gap_app();
        append(&mut app, 200.0, 700.0);
        let before = app.document.serialize_for_save([0.0; 2]).unwrap();
        let start = PhysicalPosition::new(90.0, 150.0);
        app.start_gap_gesture(start);
        assert!(matches!(
            app.interaction.mode,
            InteractionMode::Spacing(GapGesture::Insert { ids: None, .. })
        ));
        let drop = PhysicalPosition::new(90.0, 250.0);
        app.camera.update_cursor(drop);
        app.redraw();
        assert!(app.gap.outline_blocked);
        app.finish_gap_gesture(drop);
        assert_eq!(app.document.serialize_for_save([0.0; 2]).unwrap(), before);
        assert_eq!(app.document.selection_history_stroke_count(false), 0);
    }
}
