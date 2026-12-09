use crate::app::document::{TileCoord, TileRange};
use crate::{TILE_SIZE_PX, WRITING_ZOOM, app::damage::PixelRect};
use tiny_skia::Transform;
use winit::dpi::PhysicalPosition;

#[derive(Clone, Copy)]
pub struct CameraSnapshot {
    // Writing mode is always 1.0x with integer physical-pixel pan.
    pub pan: [i32; 2],
}

#[derive(Clone, Copy, Default)]
pub enum ViewMode {
    #[default]
    Writing,
    Overview {
        writing_camera: CameraSnapshot,
    },
}

impl ViewMode {
    pub fn is_overview(&self) -> bool {
        matches!(self, Self::Overview { .. })
    }
}

pub struct Camera {
    // Integer pan is a structural invariant in both modes. Overview may use a
    // fractional zoom, but its final origin is also rounded to physical pixels.
    pub pan: [i32; 2],
    // Writing mode always uses WRITING_ZOOM; overview temporarily changes it.
    pub zoom: f32,
    pub cursor_screen: PhysicalPosition<f64>,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            pan: [0, 0],
            zoom: WRITING_ZOOM,
            cursor_screen: PhysicalPosition::new(0.0, 0.0),
        }
    }
}

impl Camera {
    // Reconstruct the integer writing-camera pan which places a persisted
    // world-space point at the centre of a newly sized viewport.
    pub fn pan_for_world_center(center: [f32; 2], width: u32, height: u32) -> [i32; 2] {
        [
            (width as f32 * 0.5 - center[0] * WRITING_ZOOM).round() as i32,
            (height as f32 * 0.5 - center[1] * WRITING_ZOOM).round() as i32,
        ]
    }

    pub fn tiles_for_screen_rect(&self, rect: PixelRect) -> TileRange {
        // PixelRect uses exclusive maxima. Integer Euclidean division gives
        // floor-based tile coordinates even when the camera pan is negative.
        let tile_x = |x: u32| {
            (i64::from(x) - i64::from(self.pan[0])).div_euclid(i64::from(TILE_SIZE_PX)) as i32
        };
        let tile_y = |y: u32| {
            (i64::from(y) - i64::from(self.pan[1])).div_euclid(i64::from(TILE_SIZE_PX)) as i32
        };
        debug_assert!(rect.x0 < rect.x1 && rect.y0 < rect.y1);
        TileRange {
            min: TileCoord {
                x: tile_x(rect.x0),
                y: tile_y(rect.y0),
            },
            max: TileCoord {
                x: tile_x(rect.x1 - 1),
                y: tile_y(rect.y1 - 1),
            },
        }
    }

    pub fn transform(&self) -> Transform {
        Transform::from_scale(self.zoom, self.zoom)
            .post_translate(self.pan[0] as f32, self.pan[1] as f32)
    }

    pub fn update_cursor(&mut self, position: PhysicalPosition<f64>) {
        self.cursor_screen = position;
    }

    pub fn pan_by(&mut self, dx: i32, dy: i32) {
        self.pan[0] = self.pan[0].saturating_add(dx);
        self.pan[1] = self.pan[1].saturating_add(dy);
    }

    pub fn screen_to_world(&self, pos: PhysicalPosition<f64>) -> [f32; 2] {
        [
            (pos.x as f32 - self.pan[0] as f32) / self.zoom,
            (pos.y as f32 - self.pan[1] as f32) / self.zoom,
        ]
    }
}
