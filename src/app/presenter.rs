use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::rc::Rc;

use softbuffer::{Rect, Surface};
use tiny_skia::{Paint, PathBuilder, Pixmap, Stroke as SkiaStroke};
use winit::window::Window;

use crate::app::camera::Camera;
use crate::app::damage::{add_damage_rect, coalesce_ordered};
use crate::app::document::VectorStroke;
use crate::app::{InteractionMode, PixelRect};

// xor colors to invert them
const RGB_INVERT_MASK: u32 = 0x00FF_FFFF;

// Pack one RGB pixel into softbuffer's 0x00RRGGBB format. Inversion is a
// branch-free XOR selected once by the caller for the whole row/frame.
#[inline]
fn pack_rgb(red: u8, green: u8, blue: u8, xor: u32) -> u32 {
    ((u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue)) ^ xor
}

#[inline]
fn convert_row(destination: &mut [u32], source_rgba: &[u8], xor: u32) {
    debug_assert_eq!(destination.len(), source_rgba.len() / 4);
    for (destination_pixel, rgba) in destination.iter_mut().zip(source_rgba.chunks_exact(4)) {
        *destination_pixel = pack_rgb(rgba[0], rgba[1], rgba[2], xor);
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
    pub fn stroke_damage_rects(&self, stroke: &VectorStroke, camera: &Camera) -> Vec<PixelRect> {
        let Some((frame_width, frame_height)) = self.frame_dimensions() else {
            return Vec::new();
        };
        let mut damages = Vec::new();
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

        coalesce_ordered(segment_rects.flatten(), &mut damages);
        damages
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
        let mut damages = Vec::with_capacity(points.len().saturating_sub(1));
        for pair in points.windows(2) {
            let start = pair[0];
            let end = pair[1];
            if let Some(rect) = PixelRect::from_bounds(
                start[0].min(end[0]) * camera.zoom + camera.pan[0] as f32,
                start[1].min(end[1]) * camera.zoom + camera.pan[1] as f32,
                start[0].max(end[0]) * camera.zoom + camera.pan[0] as f32,
                start[1].max(end[1]) * camera.zoom + camera.pan[1] as f32,
                padding,
                frame_width,
                frame_height,
            ) {
                add_damage_rect(&mut damages, rect);
            }
        }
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
        let strip_count = (screen_length / DAMAGE_STRIP_LENGTH_PX)
            .ceil()
            .max(1.0) as usize;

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
    ) -> Vec<PixelRect> {
        let Some((frame_width, frame_height)) = self.frame_dimensions() else {
            return Vec::new();
        };
        let total = points.len();
        if *rendered == 0 || total <= *rendered {
            return Vec::new();
        }

        let first_new = *rendered;
        let padding = width * camera.zoom * 0.5 + 2.0;
        let mut damages = Vec::with_capacity(total - first_new);
        let mut previous = points[first_new - 1];
        for &point in &points[first_new..] {
            if let Some(rect) = PixelRect::from_bounds(
                previous[0].min(point[0]) * camera.zoom + camera.pan[0] as f32,
                previous[1].min(point[1]) * camera.zoom + camera.pan[1] as f32,
                previous[0].max(point[0]) * camera.zoom + camera.pan[0] as f32,
                previous[1].max(point[1]) * camera.zoom + camera.pan[1] as f32,
                padding,
                frame_width,
                frame_height,
            ) {
                add_damage_rect(&mut damages, rect);
            }
            previous = point;
        }

        let mut path_builder = PathBuilder::new();
        let first = points[first_new - 1];
        path_builder.move_to(first[0], first[1]);
        for point in &points[first_new..] {
            path_builder.line_to(point[0], point[1]);
        }
        let Some(path) = path_builder.finish() else {
            return Vec::new();
        };

        let Some(frame) = self.frame_pixmap.as_mut() else {
            return Vec::new();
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
        damages
    }

    fn render_pan_frame(&mut self, interaction: &InteractionMode) -> bool {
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

        let presented = buffer.present().is_ok();
        if presented {
            self.damage_history.clear();
            self.pending_damage.clear();
            self.pending_damage
                .push(PixelRect::full(width as u32, height as u32));
        }
        presented
    }

    pub fn render(&mut self, interaction: &InteractionMode, window_redraw: bool) -> bool {
        if matches!(interaction, InteractionMode::Panning { .. }) {
            return self.render_pan_frame(interaction);
        }

        // An idle redraw can skip acquiring a Softbuffer buffer. Damage
        // history is cleared on resize and records only successful presents,
        // so the Wayland fallback requires a buffer at the current size.
        if self.pending_damage.is_empty() {
            if window_redraw && !self.damage_history.is_empty() {
                self.commit_wayland_surface();
            }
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

    fn commit_wayland_surface(&self) {
        // Winit requests a redraw after acknowledging a configure and stages
        // any decoration updates before dispatching it. An idle canvas can
        // complete the configure with the buffer it already presented.
        #[cfg(all(
            unix,
            not(target_vendor = "apple"),
            not(any(target_os = "android", target_os = "emscripten", target_os = "redox"))
        ))]
        if let Some(window) = self
            .surface
            .as_ref()
            .and_then(|surface| surface.window().cast_ref::<winit::platform::wayland::Window>())
        {
            window.surface().commit();
        }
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
