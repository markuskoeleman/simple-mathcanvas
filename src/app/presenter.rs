use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::rc::Rc;

use softbuffer::{Rect, Surface};
use tiny_skia::{Paint, PathBuilder, Pixmap, PremultipliedColorU8, Stroke as SkiaStroke};
use winit::window::Window;

use crate::app::camera::Camera;
use crate::app::damage::{add_damage_rect, coalesce_ordered};
use crate::app::document::VectorStroke;
use crate::app::{InteractionMode, PixelRect};

// xor colors to invert them
const RGB_INVERT_MASK: u32 = 0x00FF_FFFF;

// Load whole pixels so LLVM can vectorize the channel swap and alpha mask.
#[inline]
fn convert_row(destination: &mut [u32], source_rgba: &[u8], xor: u32) {
    debug_assert_eq!(source_rgba.len(), destination.len() * 4);
    for (destination, rgba) in destination.iter_mut().zip(source_rgba.chunks_exact(4)) {
        *destination = (u32::from_be_bytes(rgba.try_into().unwrap()) >> 8) ^ xor;
    }
}

// A4 with 10 mm margins leaves a 190 x 277 mm writing area.
pub(super) const GUIDE_WIDTH: i64 = 1600;
const TICK_LENGTH: i64 = 20;

pub(super) struct PrintGuide {
    pub origin: [i64; 2],
    pub bottom: u32,
}

impl PrintGuide {
    const STEP: i64 = GUIDE_WIDTH * 277;

    fn boundary(page: i64) -> i64 {
        (page * Self::STEP + 95).div_euclid(190)
    }

    // Invert the rounded boundary so a tick belongs to the page starting there.
    fn page_at(y: i64) -> i64 {
        (y * 190 + 94).div_euclid(Self::STEP)
    }

    pub(super) fn page_bounds(y: i64) -> [i64; 2] {
        let page = Self::page_at(y);
        [Self::boundary(page), Self::boundary(page + 1)]
    }

    // Use identical clipping for drawing and for restoring the pixels on toggle.
    pub fn strips(&self, rect: PixelRect, mut emit: impl FnMut(PixelRect)) {
        let bottom = rect.y1.min(self.bottom);
        if rect.y0 >= bottom {
            return;
        }
        let [left, top] = self.origin;
        let right = left + GUIDE_WIDTH;
        let x0 = i64::from(rect.x0);
        let x1 = i64::from(rect.x1);
        for (edge, start) in [(left, left), (right, right - TICK_LENGTH + 1)] {
            let from = start.max(x0);
            let to = (start + TICK_LENGTH).min(x1);
            if from >= to {
                continue;
            }
            if (x0..x1).contains(&edge) {
                emit(PixelRect {
                    x0: edge as u32,
                    x1: edge as u32 + 1,
                    y0: rect.y0,
                    y1: bottom,
                });
            }
            // Round each boundary from its absolute page index, so fractional
            // page heights don't accumulate error above or below the origin.
            let mut page = Self::page_at(i64::from(rect.y0) - top);
            loop {
                let y = top + Self::boundary(page);
                if y >= i64::from(bottom) {
                    break;
                }
                if y >= i64::from(rect.y0) {
                    emit(PixelRect {
                        x0: from as u32,
                        x1: to as u32,
                        y0: y as u32,
                        y1: y as u32 + 1,
                    });
                }
                page += 1;
            }
        }
    }

    // Only touch blank pixels in the outgoing buffer, preserving ink and previews.
    fn draw(&self, pixels: &mut [u32], width: usize, rect: PixelRect, background: u32) {
        self.strips(rect, |strip| {
            for y in strip.y0..strip.y1 {
                let row = y as usize * width;
                for pixel in &mut pixels[row + strip.x0 as usize..row + strip.x1 as usize] {
                    if *pixel == background {
                        *pixel = background ^ 0x0024303c;
                    }
                }
            }
        });
    }
}

#[derive(Default)]
pub struct Presenter {
    surface: Option<Surface<Rc<dyn Window>, Rc<dyn Window>>>,
    frame_pixmap: Option<Pixmap>,
    invert_contrast: bool,
    pending_damage: Vec<PixelRect>,
    damage_history: VecDeque<Vec<PixelRect>>,
    update_rects: Vec<PixelRect>,
    softbuffer_damage: Vec<Rect>,
    recycled_damage: Vec<PixelRect>,
}

impl Presenter {
    pub fn frame_dimensions(&self) -> Option<(u32, u32)> {
        self.frame_pixmap
            .as_ref()
            .map(|frame| (frame.width(), frame.height()))
    }

    pub fn frame(&self) -> Option<&Pixmap> {
        self.frame_pixmap.as_ref()
    }

    pub fn frame_mut(&mut self) -> Option<&mut Pixmap> {
        self.frame_pixmap.as_mut()
    }

    pub fn set_frame_size(&mut self, width: u32, height: u32) {
        self.frame_pixmap = Pixmap::new(width, height);
        self.pending_damage.clear();
        self.damage_history.clear();
        self.update_rects.clear();
        self.softbuffer_damage.clear();
        self.recycled_damage.clear();
    }

    pub fn set_surface(&mut self, surface: Surface<Rc<dyn Window>, Rc<dyn Window>>) {
        self.surface = Some(surface);
    }

    pub fn resize_surface(&mut self, width: NonZeroU32, height: NonZeroU32) {
        if let Some(surface) = self.surface.as_mut() {
            let _ = surface.resize(width, height);
        }
    }

    pub fn is_inverted(&self) -> bool {
        self.invert_contrast
    }

    pub fn toggle_invert(&mut self) {
        self.invert_contrast = !self.invert_contrast;
    }

    // Presenter owns screen-space damage calculation because these rectangles
    // describe pixels that must be restored and presented, not document bounds.
    pub fn add_stroke_damage(
        &self,
        stroke: &VectorStroke,
        camera: &Camera,
        damages: &mut Vec<PixelRect>,
    ) {
        let Some((frame_width, frame_height)) = self.frame_dimensions() else {
            return;
        };
        let padding = stroke.width * camera.zoom * 0.5 + 2.0;

        let segment_rects = stroke
            .segments
            .iter()
            .scan(stroke.start, |curve_start, segment| {
                let start = *curve_start;
                *curve_start = segment.end;
                let min_x = start[0]
                    .min(segment.ctrl1[0])
                    .min(segment.ctrl2[0])
                    .min(segment.end[0]);
                let min_y = start[1]
                    .min(segment.ctrl1[1])
                    .min(segment.ctrl2[1])
                    .min(segment.end[1]);
                let max_x = start[0]
                    .max(segment.ctrl1[0])
                    .max(segment.ctrl2[0])
                    .max(segment.end[0]);
                let max_y = start[1]
                    .max(segment.ctrl1[1])
                    .max(segment.ctrl2[1])
                    .max(segment.end[1]);

                // `scan` uses its outer `Option` to signal iterator termination.
                // Wrap the optional rectangle in `Some` so an off-screen segment
                // is skipped by `flatten()` rather than ending the scan early.
                Some(PixelRect::from_bounds(
                    min_x * camera.zoom + camera.pan[0] as f32,
                    min_y * camera.zoom + camera.pan[1] as f32,
                    max_x * camera.zoom + camera.pan[0] as f32,
                    max_y * camera.zoom + camera.pan[1] as f32,
                    padding,
                    frame_width,
                    frame_height,
                ))
            });

        coalesce_ordered(segment_rects.flatten(), damages);
    }

    pub fn stroke_commit_damage_rects(
        &self,
        stroke: &VectorStroke,
        preview_points: &[[f32; 2]],
        camera: &Camera,
        preview_width: f32,
    ) -> Vec<PixelRect> {
        let Some((frame_width, frame_height)) = self.frame_dimensions() else {
            return Vec::new();
        };
        let mut damages = Vec::new();
        let stroke_padding = stroke.width * camera.zoom * 0.5 + 2.0;
        let preview_padding = preview_width * camera.zoom * 0.5 + 2.0;

        let segment_rects = stroke
            .segments
            .iter()
            .scan(stroke.start, |curve_start, segment| {
                let start = *curve_start;
                *curve_start = segment.end;
                let min_x = start[0]
                    .min(segment.ctrl1[0])
                    .min(segment.ctrl2[0])
                    .min(segment.end[0]);
                let min_y = start[1]
                    .min(segment.ctrl1[1])
                    .min(segment.ctrl2[1])
                    .min(segment.end[1]);
                let max_x = start[0]
                    .max(segment.ctrl1[0])
                    .max(segment.ctrl2[0])
                    .max(segment.end[0]);
                let max_y = start[1]
                    .max(segment.ctrl1[1])
                    .max(segment.ctrl2[1])
                    .max(segment.end[1]);

                // Keep scanning when a segment is outside the framebuffer; the
                // inner `Option` is flattened away after `scan` has advanced state.
                Some(PixelRect::from_bounds(
                    min_x * camera.zoom + camera.pan[0] as f32,
                    min_y * camera.zoom + camera.pan[1] as f32,
                    max_x * camera.zoom + camera.pan[0] as f32,
                    max_y * camera.zoom + camera.pan[1] as f32,
                    stroke_padding,
                    frame_width,
                    frame_height,
                ))
            });

        let preview_rects = preview_points.windows(2).filter_map(|pair| {
            let a = pair[0];
            let b = pair[1];
            PixelRect::from_bounds(
                a[0].min(b[0]) * camera.zoom + camera.pan[0] as f32,
                a[1].min(b[1]) * camera.zoom + camera.pan[1] as f32,
                a[0].max(b[0]) * camera.zoom + camera.pan[0] as f32,
                a[1].max(b[1]) * camera.zoom + camera.pan[1] as f32,
                preview_padding,
                frame_width,
                frame_height,
            )
        });

        coalesce_ordered(segment_rects.flatten().chain(preview_rects), &mut damages);
        damages
    }

    // Compute narrow damage rectangles along a sampled polyline. This is used
    // only when switching away from a freehand preview, so we can restore the
    // pixels it previously painted without rebuilding the complete frame.
    pub fn preview_polyline_damage_rects(
        &self,
        points: &[[f32; 2]],
        camera: &Camera,
        width: f32,
    ) -> Vec<PixelRect> {
        let Some((frame_width, frame_height)) = self.frame_dimensions() else {
            return Vec::new();
        };

        let padding = width * camera.zoom * 0.5 + 2.0;
        let mut damages = Vec::new();
        let rects = points.windows(2).filter_map(|pair| {
            let start = pair[0];
            let end = pair[1];
            PixelRect::from_bounds(
                start[0].min(end[0]) * camera.zoom + camera.pan[0] as f32,
                start[1].min(end[1]) * camera.zoom + camera.pan[1] as f32,
                start[0].max(end[0]) * camera.zoom + camera.pan[0] as f32,
                start[1].max(end[1]) * camera.zoom + camera.pan[1] as f32,
                padding,
                frame_width,
                frame_height,
            )
        });
        coalesce_ordered(rects, &mut damages);
        damages
    }

    // Draw the Shift-constrained preview as one straight tiny-skia path. Damage
    // is split into short screen-space strips so a long diagonal line does not
    // force the presenter to copy its entire bounding box on every pointer move.
    // The caller supplies a reusable Vec to avoid allocating on each redraw.
    pub fn draw_straight_line_preview(
        &mut self,
        start: [f32; 2],
        end: [f32; 2],
        camera: &Camera,
        color: [u8; 4],
        width: f32,
        damages: &mut Vec<PixelRect>,
    ) {
        damages.clear();
        let Some((frame_width, frame_height)) = self.frame_dimensions() else {
            return;
        };

        let padding = width * camera.zoom * 0.5 + 2.0;
        let line_end = if start == end {
            [end[0] + 0.01, end[1] + 0.01]
        } else {
            end
        };
        let screen_start = [
            start[0] * camera.zoom + camera.pan[0] as f32,
            start[1] * camera.zoom + camera.pan[1] as f32,
        ];
        let screen_end = [
            line_end[0] * camera.zoom + camera.pan[0] as f32,
            line_end[1] * camera.zoom + camera.pan[1] as f32,
        ];

        // Bound each damage region to roughly 64 screen pixels along the line.
        const DAMAGE_STRIP_LENGTH_PX: f32 = 64.0;
        let dx = screen_end[0] - screen_start[0];
        let dy = screen_end[1] - screen_start[1];
        let screen_length = dx.hypot(dy);
        let strip_count = (screen_length / DAMAGE_STRIP_LENGTH_PX).ceil().max(1.0) as usize;

        for index in 0..strip_count {
            let t0 = index as f32 / strip_count as f32;
            let t1 = (index + 1) as f32 / strip_count as f32;
            let x0 = screen_start[0] + dx * t0;
            let y0 = screen_start[1] + dy * t0;
            let x1 = screen_start[0] + dx * t1;
            let y1 = screen_start[1] + dy * t1;

            if let Some(rect) = PixelRect::from_bounds(
                x0.min(x1),
                y0.min(y1),
                x0.max(x1),
                y0.max(y1),
                padding,
                frame_width,
                frame_height,
            ) {
                damages.push(rect);
            }
        }

        let mut path_builder = PathBuilder::new();
        path_builder.move_to(start[0], start[1]);
        path_builder.line_to(line_end[0], line_end[1]);
        let Some(path) = path_builder.finish() else {
            damages.clear();
            return;
        };

        let Some(frame) = self.frame_pixmap.as_mut() else {
            damages.clear();
            return;
        };
        let mut paint = Paint::default();
        paint.set_color_rgba8(color[0], color[1], color[2], color[3]);
        paint.anti_alias = true;
        let stroke = SkiaStroke {
            width,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        };
        frame.stroke_path(&path, &paint, &stroke, camera.transform(), None);
    }

    pub fn draw_preview_segments(
        &mut self,
        points: &[[f32; 2]],
        rendered: &mut usize,
        camera: &Camera,
        color: [u8; 4],
        width: f32,
    ) {
        let Some((frame_width, frame_height)) = self.frame_dimensions() else {
            return;
        };
        let total = points.len();
        if *rendered == 0 || total <= *rendered {
            return;
        }

        let first_new = *rendered;
        let padding = width * camera.zoom * 0.5 + 2.0;
        let mut damage_rects = points[first_new - 1..]
            .windows(2)
            .filter_map(|pair| {
                let previous = pair[0];
                let point = pair[1];
                PixelRect::from_bounds(
                    previous[0].min(point[0]) * camera.zoom + camera.pan[0] as f32,
                    previous[1].min(point[1]) * camera.zoom + camera.pan[1] as f32,
                    previous[0].max(point[0]) * camera.zoom + camera.pan[0] as f32,
                    previous[1].max(point[1]) * camera.zoom + camera.pan[1] as f32,
                    padding,
                    frame_width,
                    frame_height,
                )
            })
            .peekable();

        if damage_rects.peek().is_none() {
            *rendered = total;
            return;
        }

        let mut path_builder =
            PathBuilder::with_capacity(total - first_new + 1, total - first_new + 1);
        let first = points[first_new - 1];
        path_builder.move_to(first[0], first[1]);
        for point in &points[first_new..] {
            path_builder.line_to(point[0], point[1]);
        }
        let Some(path) = path_builder.finish() else {
            return;
        };

        let Some(frame) = self.frame_pixmap.as_mut() else {
            return;
        };
        let mut paint = Paint::default();
        paint.set_color_rgba8(color[0], color[1], color[2], color[3]);
        paint.anti_alias = true;
        let stroke = SkiaStroke {
            width,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        };
        frame.stroke_path(&path, &paint, &stroke, camera.transform(), None);
        *rendered = total;
        coalesce_ordered(damage_rects, &mut self.pending_damage);
    }

    fn render_pan_frame(
        &mut self,
        interaction: &InteractionMode,
        guide: Option<PrintGuide>,
    ) -> bool {
        let invert = self.invert_contrast;
        let xor = if invert { RGB_INVERT_MASK } else { 0 };
        let background = xor;
        let [dx, dy] = match interaction {
            InteractionMode::Panning { offset, .. } => *offset,
            _ => return false,
        };

        let Some(frame) = self.frame_pixmap.as_ref() else {
            return false;
        };
        let width = frame.width() as usize;
        let height = frame.height() as usize;
        let source = frame.data();

        let Some(surface) = self.surface.as_mut() else {
            return false;
        };
        let Ok(mut buffer) = surface.buffer_mut() else {
            return false;
        };
        if buffer.len() != width * height {
            return false;
        }

        let dx = dx as i64;
        let dy = dy as i64;
        let w = width as i64;
        // Horizontal validity is identical on every row. Calculate it once
        // and convert only the contiguous source span that remains visible.
        let x_start = dx.clamp(0, w) as usize;
        let x_end = (w + dx).clamp(0, w) as usize;

        for y in 0..height {
            let destination_row = &mut buffer[y * width..(y + 1) * width];
            let source_y = y as i64 - dy;
            if source_y < 0 || source_y >= height as i64 {
                destination_row.fill(background);
                continue;
            }

            destination_row[..x_start].fill(background);
            destination_row[x_end..].fill(background);
            if x_start < x_end {
                let source_row_start = source_y as usize * width * 4;
                let source_row = &source[source_row_start..source_row_start + width * 4];
                let source_x_start = (x_start as i64 - dx) as usize;
                let source_start = source_x_start * 4;
                let source_end = source_start + (x_end - x_start) * 4;
                convert_row(
                    &mut destination_row[x_start..x_end],
                    &source_row[source_start..source_end],
                    xor,
                );
            }
        }

        if let Some(guide) = guide {
            guide.draw(
                &mut buffer,
                width,
                PixelRect::full(width as u32, height as u32),
                background,
            );
        }
        let presented = buffer.present().is_ok();
        if presented {
            self.damage_history.clear();
            self.pending_damage.clear();
            self.pending_damage
                .push(PixelRect::full(width as u32, height as u32));
        }
        presented
    }

    pub(super) fn render(
        &mut self,
        interaction: &InteractionMode,
        guide: Option<PrintGuide>,
    ) -> bool {
        if matches!(interaction, InteractionMode::Panning { .. }) {
            return self.render_pan_frame(interaction, guide);
        }

        // No canonical-frame changes means there is nothing new to submit.
        // Do this before acquiring a softbuffer buffer: an idle redraw should
        // not acquire/commit a buffer merely to replay historical backbuffer
        // repair damage.
        if self.pending_damage.is_empty() {
            return false;
        }

        let invert = self.invert_contrast;
        let xor = if invert { RGB_INVERT_MASK } else { 0 };
        let (Some(surface), Some(frame)) = (self.surface.as_mut(), self.frame_pixmap.as_ref())
        else {
            return false;
        };
        let width = frame.width() as usize;
        let height = frame.height() as usize;
        let source = frame.data();

        let Ok(mut buffer) = surface.buffer_mut() else {
            return false;
        };
        debug_assert_eq!(buffer.len(), width * height);

        let age = buffer.age() as usize;
        let full_rect = PixelRect::full(width as u32, height as u32);
        let previous_frames_needed = age.saturating_sub(1);
        let needs_full_copy = age == 0 || previous_frames_needed > self.damage_history.len();

        self.update_rects.clear();
        if needs_full_copy {
            self.update_rects.push(full_rect);
        } else {
            self.update_rects
                .extend(self.pending_damage.iter().copied());

            // A softbuffer buffer may be older than one frame. Reapply every
            // intervening frame's damage, preserving disjoint regions.
            for previous_damage in self
                .damage_history
                .iter()
                .rev()
                .take(previous_frames_needed)
            {
                for rect in previous_damage.iter().copied() {
                    add_damage_rect(&mut self.update_rects, rect);
                }
            }
        }

        if self.update_rects.is_empty() {
            return false;
        }

        // Convert only damaged RGBA pixels to softbuffer's 0x00RRGGBB format.
        // The Pixmap is the sole canonical framebuffer; inversion is a
        // presentation transform and never mutates cached or source pixels.
        for rect in &self.update_rects {
            for y in rect.y0 as usize..rect.y1 as usize {
                let pixel_start = y * width + rect.x0 as usize;
                let pixel_end = y * width + rect.x1 as usize;
                let source_start = pixel_start * 4;
                let source_end = pixel_end * 4;
                let source_row = &source[source_start..source_end];
                let destination_row = &mut buffer[pixel_start..pixel_end];

                convert_row(destination_row, source_row, xor);
            }
        }

        if let Some(guide) = guide {
            for &rect in &self.update_rects {
                guide.draw(&mut buffer, width, rect, xor);
            }
        }

        // `update_rects` repairs the acquired backbuffer and may include
        // damage from older frames when buffer age > 1. The compositor's
        // damage region is different: only the current frame's changes differ
        // from the currently displayed surface. If this is a full copy (age
        // zero or insufficient history), report the whole buffer as damage.
        self.softbuffer_damage.clear();
        if needs_full_copy {
            self.softbuffer_damage.push(full_rect.to_softbuffer_rect());
        } else {
            self.softbuffer_damage.extend(
                self.pending_damage
                    .iter()
                    .copied()
                    .map(PixelRect::to_softbuffer_rect),
            );
        }
        let presented = buffer.present_with_damage(&self.softbuffer_damage).is_ok();
        if presented {
            // Only a successful present consumes current damage. On failure,
            // pending_damage and the existing history remain intact so a later
            // redraw can retry without losing any changed pixels.
            // Rotate damage vectors through a small pool. This avoids cloning
            // the current rectangles and, after the history fills, reuses the
            // oldest vector's allocation for the next frame.
            let recycled = std::mem::take(&mut self.recycled_damage);
            let current_damage = std::mem::replace(&mut self.pending_damage, recycled);
            self.damage_history.push_back(current_damage);
            if self.damage_history.len() > 8 {
                if let Some(mut oldest) = self.damage_history.pop_front() {
                    oldest.clear();
                    self.recycled_damage = oldest;
                }
            }
        }
        presented
    }

    pub fn paint_overlay<const N: usize>(
        &mut self,
        strips: [Option<PixelRect>; N],
        color: PremultipliedColorU8,
    ) {
        let Some(frame) = &mut self.frame_pixmap else {
            return;
        };
        let width = frame.width() as usize;
        let pixels = frame.pixels_mut();
        for rect in strips.into_iter().flatten() {
            let rows = &mut pixels[rect.y0 as usize * width..rect.y1 as usize * width];
            for row in rows.chunks_exact_mut(width) {
                row[rect.x0 as usize..rect.x1 as usize].fill(color);
            }
            add_damage_rect(&mut self.pending_damage, rect);
        }
    }

    pub fn has_damage(&self) -> bool {
        !self.pending_damage.is_empty()
    }

    pub fn add_damage(&mut self, rect: PixelRect) {
        add_damage_rect(&mut self.pending_damage, rect);
    }

    pub fn mark_full_damage(&mut self) {
        if let Some(frame) = self.frame_pixmap.as_ref() {
            self.pending_damage.clear();
            self.pending_damage
                .push(PixelRect::full(frame.width(), frame.height()));
        }
        self.damage_history.clear();
    }
}

#[cfg(test)]
mod guide_tests {
    use super::*;
    #[test]
    fn guide_respects_damage_ink_and_command_bar() {
        for background in [0, RGB_INVERT_MASK] {
            let mut pixels = [background; 16];
            pixels[6] = 0x123456;
            let guide = PrintGuide {
                origin: [2, 3],
                bottom: 3,
            };
            guide.draw(
                &mut pixels,
                4,
                PixelRect {
                    x0: 0,
                    y0: 1,
                    x1: 4,
                    y1: 4,
                },
                background,
            );
            assert_eq!(pixels[2], background);
            assert_eq!(pixels[6], 0x123456);
            assert_ne!(pixels[10], background);
            assert_eq!(pixels[14], background);
            assert_eq!(pixels.iter().filter(|&&p| p != background).count(), 2);
        }
    }

    #[test]
    fn ticks_face_inward_and_follow_the_a4_ratio_in_both_directions() {
        let guide = PrintGuide {
            origin: [25, 4666],
            bottom: u32::MAX,
        };
        let mut ticks = Vec::new();
        guide.strips(PixelRect::full(1700, 9333), |r| {
            if r.x1 - r.x0 > 1 {
                ticks.push((r.x0, r.x1, r.y0));
            }
        });
        let mut expected = Vec::new();
        for (start, end) in [(25, 45), (1606, 1626)] {
            for y in [1, 2333, 4666, 6999, 9331] {
                expected.push((start, end, y));
            }
        }
        assert_eq!(ticks, expected);

        // After 19 pages the exact height is 44,320 pixels.
        let distant = PrintGuide {
            origin: [25, -44_320],
            bottom: u32::MAX,
        };
        let mut tick_at_top = false;
        distant.strips(PixelRect::full(1700, 1), |r| {
            tick_at_top |= r.x0 == 25 && r.x1 == 45;
        });
        assert!(tick_at_top);
    }

    #[test]
    fn tick_can_be_redrawn_without_its_ruler() {
        let guide = PrintGuide {
            origin: [-5, 1],
            bottom: 2,
        };
        let mut pixels = [0; 32];
        pixels[10] = 0x123456;
        guide.draw(
            &mut pixels,
            8,
            PixelRect {
                x0: 1,
                x1: 4,
                y0: 0,
                y1: 4,
            },
            0,
        );
        assert_eq!(&pixels[8..13], &[0, 0x0024303c, 0x123456, 0x0024303c, 0]);
        assert_eq!(pixels.iter().filter(|&&p| p != 0).count(), 3);
    }
}
