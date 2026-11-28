use std::collections::{HashMap, HashSet};

use tiny_skia::{Color, Pixmap, Transform};

use crate::app::camera::Camera;
use crate::app::damage::add_damage_rect;
use crate::app::document::{Document, TileCoord, tile_coords_for_bounds};
use crate::{
    TILE_SIZE_PX, WRITING_ZOOM,
    app::{PixelRect, Presenter},
};

const TILE_SIZE_WORLD: f32 = TILE_SIZE_PX as f32;
// Bound the raster cache by memory rather than tile count. A 512px RGBA8 tile
// occupies exactly 1 MiB, allowing 128 tiles within the 128 MiB soft limit.
const MAX_TILE_CACHE_BYTES: usize = 64 * 1024 * 1024;
const TILE_BITMAP_BYTES: usize = TILE_SIZE_PX as usize * TILE_SIZE_PX as usize * 4;

struct CachedTile {
    pixmap: Pixmap,
    last_used: u64,
}

// Conservative axis-aligned bounds test used after the spatial-cell query.
// Inclusive edges keep strokes touching a tile boundary in both adjacent tiles.
#[inline]
fn bounds_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

#[inline]
fn tile_bounds(coord: TileCoord) -> [f32; 4] {
    let left = coord.x as f32 * TILE_SIZE_WORLD;
    let top = coord.y as f32 * TILE_SIZE_WORLD;
    [left, top, left + TILE_SIZE_WORLD, top + TILE_SIZE_WORLD]
}

fn tile_transform(coord: TileCoord) -> Transform {
    // Writing tiles are rasterised at 1.0x with an integer world origin.
    Transform::from_scale(WRITING_ZOOM, WRITING_ZOOM).post_translate(
        -(coord.x as f32 * TILE_SIZE_WORLD),
        -(coord.y as f32 * TILE_SIZE_WORLD),
    )
}

// Copy the intersection of one 512x512 world-aligned tile into the canonical
// framebuffer. Both the tile origin and writing-camera pan are integer pixels,
// so no filtering, interpolation, or per-pixel coordinate calculation is needed.
fn composite_tile_region(
    destination: &mut Pixmap,
    source: &Pixmap,
    coord: TileCoord,
    clip: PixelRect,
    pan: [i32; 2],
) {
    debug_assert_eq!(source.width(), TILE_SIZE_PX);
    debug_assert_eq!(source.height(), TILE_SIZE_PX);

    let tile_left = i64::from(coord.x) * i64::from(TILE_SIZE_PX) + i64::from(pan[0]);
    let tile_top = i64::from(coord.y) * i64::from(TILE_SIZE_PX) + i64::from(pan[1]);
    let tile_right = tile_left + i64::from(TILE_SIZE_PX);
    let tile_bottom = tile_top + i64::from(TILE_SIZE_PX);

    let x0 = tile_left.max(i64::from(clip.x0)).max(0);
    let y0 = tile_top.max(i64::from(clip.y0)).max(0);
    let x1 = tile_right
        .min(i64::from(clip.x1))
        .min(i64::from(destination.width()));
    let y1 = tile_bottom
        .min(i64::from(clip.y1))
        .min(i64::from(destination.height()));

    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let source_width = source.width() as usize;
    let destination_width = destination.width() as usize;
    let source_stride = source_width * 4;
    let destination_stride = destination_width * 4;
    let copy_width = (x1 - x0) as usize;
    let copy_height = (y1 - y0) as usize;
    let source_x = (x0 - tile_left) as usize;
    let source_y = (y0 - tile_top) as usize;
    let destination_x = x0 as usize;
    let destination_y = y0 as usize;
    let copy_bytes = copy_width * 4;
    let source_data = source.data();
    let destination_data = destination.data_mut();

    let source_x_byte = source_x * 4;
    let destination_x_byte = destination_x * 4;
    for row in 0..copy_height {
        let source_start = (source_y + row) * source_stride + source_x_byte;
        let destination_start = (destination_y + row) * destination_stride + destination_x_byte;
        destination_data[destination_start..destination_start + copy_bytes]
            .copy_from_slice(&source_data[source_start..source_start + copy_bytes]);
    }
}

#[derive(Default)]
pub struct TileRenderer {
    rendered_tiles: HashMap<TileCoord, CachedTile>,
    usage_clock: u64,
    pending_frame_damage: Vec<PixelRect>,
    // Reused storage for LRU eviction candidates.
    eviction_candidates: Vec<(u64, TileCoord)>,
    frame_dirty: bool,
}

impl TileRenderer {
    fn ensure_tile_rendered(&mut self, document: &mut Document, coord: TileCoord) {
        self.usage_clock = self.usage_clock.wrapping_add(1);
        let use_stamp = self.usage_clock;
        if let Some(tile) = self.rendered_tiles.get_mut(&coord) {
            tile.last_used = use_stamp;
            return;
        }

        let bounds = tile_bounds(coord);
        let transform = tile_transform(coord);
        // Keep empty tiles implicit; only allocate a pixmap when at least one
        // stroke's conservative bounds intersects this exact tile.
        let mut pixmap: Option<Pixmap> = None;
        document.for_each_stroke_render_data_intersecting(bounds, |_, stroke, path| {
            if !bounds_overlap(stroke.bounds, bounds) {
                return;
            }

            let tile_pixmap = pixmap.get_or_insert_with(|| {
                let mut tile = Pixmap::new(TILE_SIZE_PX, TILE_SIZE_PX)
                    .expect("failed to allocate canvas tile pixmap");
                tile.fill(Color::from_rgba8(0, 0, 0, 255));
                tile
            });
            stroke.draw_to_pixmap(path, tile_pixmap, transform);
        });

        let Some(pixmap) = pixmap else {
            return;
        };
        self.rendered_tiles.insert(
            coord,
            CachedTile {
                pixmap,
                last_used: use_stamp,
            },
        );
    }

    fn evict_old_tiles(&mut self, visible: &HashSet<TileCoord>) {
        let cached_bytes = self.rendered_tiles.len().saturating_mul(TILE_BITMAP_BYTES);
        if cached_bytes <= MAX_TILE_CACHE_BYTES {
            return;
        }

        self.eviction_candidates.clear();
        self.eviction_candidates.extend(
            self.rendered_tiles
                .iter()
                .filter(|(coord, _)| !visible.contains(*coord))
                .map(|(coord, tile)| (tile.last_used, *coord)),
        );

        let bytes_to_free = cached_bytes - MAX_TILE_CACHE_BYTES;
        let required = bytes_to_free / TILE_BITMAP_BYTES
            + if bytes_to_free % TILE_BITMAP_BYTES == 0 {
                0
            } else {
                1
            };
        let evict_count = required.min(self.eviction_candidates.len());

        if evict_count < self.eviction_candidates.len() {
            self.eviction_candidates
                .select_nth_unstable_by_key(evict_count, |(last_used, _)| *last_used);
        }
        for &(_, coord) in self.eviction_candidates.iter().take(evict_count) {
            self.rendered_tiles.remove(&coord);
        }
    }

    #[inline]
    fn tile_overlaps_bounds(coord: TileCoord, bounds: [f32; 4]) -> bool {
        bounds_overlap(tile_bounds(coord), bounds)
    }

    pub fn append_stroke_to_cached_tiles(
        &mut self,
        document: &Document,
        stroke_id: usize,
        bounds: [f32; 4],
    ) {
        let Some((stroke, path)) = document.stroke_render_data(stroke_id) else {
            return;
        };

        // A stroke usually affects only a handful of tiles. Look those up
        // directly instead of scanning the entire cache. For unusually large
        // stroke bounds (for example, a long diagonal), scanning the cache is
        // cheaper than probing every coordinate in the bounding rectangle.
        // Both paths use the same inclusive tile-boundary convention as
        // tile_coords_for_bounds() and tile_overlaps_bounds().
        let min_x_floor = (bounds[0] / TILE_SIZE_WORLD).floor() as i32;
        let min_y_floor = (bounds[1] / TILE_SIZE_WORLD).floor() as i32;
        // The existing overlap test is inclusive: a bounds minimum that lands
        // exactly on a tile edge also touches the tile immediately before it.
        // Preserve that conservative edge behaviour in the direct lookup range.
        let min_x = if bounds[0] == min_x_floor as f32 * TILE_SIZE_WORLD {
            min_x_floor.saturating_sub(1)
        } else {
            min_x_floor
        };
        let min_y = if bounds[1] == min_y_floor as f32 * TILE_SIZE_WORLD {
            min_y_floor.saturating_sub(1)
        } else {
            min_y_floor
        };
        let max_x = (bounds[2] / TILE_SIZE_WORLD).floor() as i32;
        let max_y = (bounds[3] / TILE_SIZE_WORLD).floor() as i32;
        let columns = (i64::from(max_x) - i64::from(min_x) + 1).max(0) as u64;
        let rows = (i64::from(max_y) - i64::from(min_y) + 1).max(0) as u64;
        let candidate_tiles = columns.saturating_mul(rows);
        let cached_tiles = self.rendered_tiles.len() as u64;
        let use_stamp = self.touch_clock();

        if candidate_tiles <= cached_tiles {
            // Common case: small stroke bounds, a few hash lookups, and no
            // temporary Vec allocation.
            for y in min_y..=max_y {
                for x in min_x..=max_x {
                    let coord = TileCoord { x, y };
                    if let Some(tile) = self.rendered_tiles.get_mut(&coord) {
                        tile.last_used = use_stamp;
                        stroke.draw_to_pixmap(path, &mut tile.pixmap, tile_transform(coord));
                    }
                }
            }
        } else {
            // Pathological large bounds: only inspect existing cache entries,
            // rather than iterating a potentially enormous empty tile range.
            for (&coord, tile) in self.rendered_tiles.iter_mut() {
                if Self::tile_overlaps_bounds(coord, bounds) {
                    tile.last_used = use_stamp;
                    stroke.draw_to_pixmap(path, &mut tile.pixmap, tile_transform(coord));
                }
            }
        }
    }

    fn touch_clock(&mut self) -> u64 {
        self.usage_clock = self.usage_clock.wrapping_add(1);
        self.usage_clock
    }

    pub fn add_frame_damage(&mut self, rect: PixelRect) {
        add_damage_rect(&mut self.pending_frame_damage, rect);
    }

    pub fn take_frame_damage(&mut self) -> Vec<PixelRect> {
        std::mem::take(&mut self.pending_frame_damage)
    }

    pub fn has_frame_damage(&self) -> bool {
        !self.pending_frame_damage.is_empty()
    }

    pub fn mark_frame_dirty(&mut self) {
        self.frame_dirty = true;
    }

    pub fn frame_is_dirty(&self) -> bool {
        self.frame_dirty
    }

    pub fn mark_frame_clean(&mut self) {
        self.frame_dirty = false;
        self.pending_frame_damage.clear();
    }

    pub fn clear_frame_damage(&mut self) {
        self.pending_frame_damage.clear();
    }

    pub fn invalidate_bounds(&mut self, bounds: [f32; 4]) {
        // Only one raster scale exists, so invalidation is a direct tile-key
        // removal with no cached-level discovery or per-level coordinate work.
        for coord in tile_coords_for_bounds(bounds, TILE_SIZE_WORLD) {
            self.rendered_tiles.remove(&coord);
        }
    }

    pub fn composite_into_frame(
        &mut self,
        document: &mut Document,
        camera: &Camera,
        presenter: &mut Presenter,
        rect: PixelRect,
    ) {
        debug_assert_eq!(camera.zoom, WRITING_ZOOM);
        let visible_coords = camera.tile_coords_for_screen_rect(rect);
        for &coord in &visible_coords {
            self.ensure_tile_rendered(document, coord);
        }

        let frame_size = presenter
            .frame_dimensions()
            .map(|(width, height)| (width as usize, height as usize));
        if let (Some(destination), Some((width, _))) = (presenter.frame_mut(), frame_size) {
            // Restore the damaged region to the opaque black canvas background.
            let destination_data = destination.data_mut();
            const BACKGROUND_RGBA: [u8; 4] = [0, 0, 0, 255];
            for y in rect.y0 as usize..rect.y1 as usize {
                let pixel_start = y * width + rect.x0 as usize;
                let pixel_end = y * width + rect.x1 as usize;
                let byte_start = pixel_start * 4;
                let byte_end = pixel_end * 4;
                for pixel in destination_data[byte_start..byte_end].chunks_exact_mut(4) {
                    pixel.copy_from_slice(&BACKGROUND_RGBA);
                }
            }

            // All writing tiles are exactly 512x512 at 1.0x. Integer pan and
            // integer tile origins make direct row copies the only compositor.
            for coord in &visible_coords {
                if let Some(tile) = self.rendered_tiles.get(coord) {
                    composite_tile_region(destination, &tile.pixmap, *coord, rect, camera.pan);
                }
            }
        }

        if frame_size.is_some() {
            presenter.add_damage(rect);
        }

        // Only construct the visible set when eviction can actually be needed.
        let cached_bytes = self.rendered_tiles.len().saturating_mul(TILE_BITMAP_BYTES);
        if cached_bytes > MAX_TILE_CACHE_BYTES {
            let full = presenter
                .frame_dimensions()
                .map(|(width, height)| PixelRect::full(width, height));
            let visible_set: HashSet<TileCoord> = full
                .map(|full| {
                    camera
                        .tile_coords_for_screen_rect(full)
                        .into_iter()
                        .collect()
                })
                .unwrap_or_else(|| visible_coords.into_iter().collect());
            self.evict_old_tiles(&visible_set);
        }
    }
}
