use std::collections::HashMap;

use tiny_skia::{Color, Pixmap, PremultipliedColorU8, Transform};

use crate::app::camera::Camera;
use crate::app::damage::add_damage_rect;
use crate::app::document::{Document, TileCoord, TileRange};
use crate::{
    TILE_SIZE_PX, WRITING_ZOOM,
    app::{PixelRect, Presenter},
};

const TILE_SIZE_WORLD: f32 = TILE_SIZE_PX as f32;
// Bound the raster cache by its bitmap memory.
const MAX_TILE_CACHE_BYTES: usize = 64 * 1024 * 1024;
const TILE_BITMAP_BYTES: usize = TILE_SIZE_PX as usize * TILE_SIZE_PX as usize * 4;

struct CachedTile {
    pixmap: Pixmap,
    last_used: u64,
}

#[inline]
fn tile_bounds(coord: TileCoord) -> [f32; 4] {
    let left = coord.x as f32 * TILE_SIZE_WORLD;
    let top = coord.y as f32 * TILE_SIZE_WORLD;
    [left, top, left + TILE_SIZE_WORLD, top + TILE_SIZE_WORLD]
}

fn tiles_touched_by_bounds(bounds: [f32; 4]) -> TileRange {
    let mut tiles = TileRange::from_bounds(bounds, TILE_SIZE_WORLD);
    // Tile raster queries use inclusive bounds. At an exact tile boundary
    // the stroke can be returned by the query for either adjoining tile.
    if bounds[0] == tiles.min.x as f32 * TILE_SIZE_WORLD {
        tiles.min.x = tiles.min.x.saturating_sub(1);
    }
    if bounds[1] == tiles.min.y as f32 * TILE_SIZE_WORLD {
        tiles.min.y = tiles.min.y.saturating_sub(1);
    }
    tiles
}

fn tile_transform(coord: TileCoord) -> Transform {
    // Writing tiles are rasterised at 1.0x with an integer world origin.
    Transform::from_scale(WRITING_ZOOM, WRITING_ZOOM).post_translate(
        -(coord.x as f32 * TILE_SIZE_WORLD),
        -(coord.y as f32 * TILE_SIZE_WORLD),
    )
}

// Each tile covers a disjoint part of the damage rectangle. Copy cached
// pixels or fill the same region with opaque black for an empty tile.
fn composite_tile_region(
    destination: &mut Pixmap,
    source: Option<&Pixmap>,
    coord: TileCoord,
    clip: PixelRect,
    pan: [i32; 2],
) {
    let size = i64::from(TILE_SIZE_PX);
    let tile_left = i64::from(coord.x) * size + i64::from(pan[0]);
    let tile_top = i64::from(coord.y) * size + i64::from(pan[1]);
    let x0 = tile_left.max(i64::from(clip.x0));
    let y0 = tile_top.max(i64::from(clip.y0));
    let x1 = (tile_left + size).min(i64::from(clip.x1));
    let y1 = (tile_top + size).min(i64::from(clip.y1));

    let destination_stride = destination.width() as usize;
    let x_range = x0 as usize..x1 as usize;
    let destination_rows = destination.pixels_mut()
        [y0 as usize * destination_stride..y1 as usize * destination_stride]
        .chunks_exact_mut(destination_stride);

    if let Some(source) = source {
        let source_stride = TILE_SIZE_PX as usize;
        let source_x = (x0 - tile_left) as usize;
        let source_pixels = &source.pixels()[(y0 - tile_top) as usize * source_stride..];
        let source_x_range = source_x..source_x + x_range.len();
        for (destination_row, source_row) in
            destination_rows.zip(source_pixels.chunks_exact(source_stride))
        {
            destination_row[x_range.clone()].copy_from_slice(&source_row[source_x_range.clone()]);
        }
    } else {
        let black = PremultipliedColorU8::from_rgba(0, 0, 0, 255).unwrap();
        for destination_row in destination_rows {
            destination_row[x_range.clone()].fill(black);
        }
    }
}

#[derive(Default)]
pub struct TileRenderer {
    rendered_tiles: HashMap<TileCoord, CachedTile>,
    usage_clock: u64,
    pending_frame_damage: Vec<PixelRect>,
    // Reused storage for LRU eviction candidates.
    eviction_candidates: Vec<((bool, u64), TileCoord)>,
    frame_dirty: bool,
}

impl TileRenderer {
    fn tile_for_render(&mut self, document: &mut Document, coord: TileCoord) -> Option<&Pixmap> {
        let use_stamp = self.touch_clock();
        let tile = match self.rendered_tiles.entry(coord) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let bounds = tile_bounds(coord);
                let transform = tile_transform(coord);
                let mut pixmap: Option<Pixmap> = None;
                document.for_each_stroke_intersecting(bounds, |_, entry| {
                    let tile_pixmap = pixmap.get_or_insert_with(|| {
                        let mut tile = Pixmap::new(TILE_SIZE_PX, TILE_SIZE_PX)
                            .expect("failed to allocate canvas tile pixmap");
                        tile.fill(Color::BLACK);
                        tile
                    });
                    entry
                        .stroke
                        .draw_to_pixmap(entry.path(), tile_pixmap, transform);
                });
                entry.insert(CachedTile {
                    pixmap: pixmap?,
                    last_used: use_stamp,
                })
            }
        };
        tile.last_used = use_stamp;
        Some(&tile.pixmap)
    }

    fn evict_old_tiles(&mut self, visible: TileRange) {
        let capacity = MAX_TILE_CACHE_BYTES / TILE_BITMAP_BYTES;
        let evict_count = self.rendered_tiles.len().saturating_sub(capacity);
        if evict_count == 0 {
            return;
        }

        self.eviction_candidates.clear();
        self.eviction_candidates.extend(
            self.rendered_tiles
                .iter()
                .map(|(&coord, tile)| ((visible.contains(coord), tile.last_used), coord)),
        );
        self.eviction_candidates
            .select_nth_unstable_by_key(evict_count, |(key, _)| *key);
        for &(_, coord) in self.eviction_candidates.iter().take(evict_count) {
            self.rendered_tiles.remove(&coord);
        }
    }

    pub fn has_cached_tile_in_bounds(&self, bounds: [f32; 4]) -> bool {
        let coords = tiles_touched_by_bounds(bounds);
        if coords.len() <= self.rendered_tiles.len() as u64 {
            coords
                .coords()
                .any(|coord| self.rendered_tiles.contains_key(&coord))
        } else {
            self.rendered_tiles
                .keys()
                .any(|&coord| coords.contains(coord))
        }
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

        let coords = tiles_touched_by_bounds(bounds);
        let use_stamp = self.touch_clock();
        if coords.len() <= self.rendered_tiles.len() as u64 {
            for coord in coords.coords() {
                if let Some(tile) = self.rendered_tiles.get_mut(&coord) {
                    tile.last_used = use_stamp;
                    stroke.draw_to_pixmap(path, &mut tile.pixmap, tile_transform(coord));
                }
            }
        } else {
            // A wide stroke can cover much more area than the entire cache.
            for (&coord, tile) in &mut self.rendered_tiles {
                if coords.contains(coord) {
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
        let coords = tiles_touched_by_bounds(bounds);
        if coords.len() <= self.rendered_tiles.len() as u64 {
            for coord in coords.coords() {
                self.rendered_tiles.remove(&coord);
            }
        } else {
            self.rendered_tiles
                .retain(|coord, _| !coords.contains(*coord));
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
        if rect.x0 >= rect.x1 || rect.y0 >= rect.y1 {
            return;
        }
        let Some(destination) = presenter.frame_mut() else {
            return;
        };
        let full = PixelRect::full(destination.width(), destination.height());
        for coord in camera.tiles_for_screen_rect(rect).coords() {
            let pixmap = self.tile_for_render(document, coord);
            composite_tile_region(destination, pixmap, coord, rect, camera.pan);
        }
        presenter.add_damage(rect);

        if self.rendered_tiles.len() > MAX_TILE_CACHE_BYTES / TILE_BITMAP_BYTES {
            self.evict_old_tiles(camera.tiles_for_screen_rect(full));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::document::VectorStroke;

    #[test]
    fn partial_composites_match_full_rebuild_across_tile_edges() {
        let mut document = Document::default();
        let mut presenter = Presenter::default();
        presenter.set_frame_size(520, 300);
        let camera = Camera {
            pan: [260, -10],
            ..Camera::default()
        };
        let mut renderer = TileRenderer::default();
        let full = PixelRect::full(520, 300);
        renderer.composite_into_frame(&mut document, &camera, &mut presenter, full);

        // These strokes cross zero and overlap an already cached tile.
        for color in [[220, 100, 60, 255], [30, 190, 220, 192]] {
            let stroke = VectorStroke::from_raw_points(
                &[[-20.0, 25.0], [4.0, 23.0], [40.0, 52.0]],
                2.2,
                color,
                1.0,
            )
            .unwrap();
            let path = stroke.build_render_path().unwrap();
            let (id, bounds) = document.append_stroke(stroke, path);
            renderer.append_stroke_to_cached_tiles(&document, id, bounds);
            renderer.composite_into_frame(
                &mut document,
                &camera,
                &mut presenter,
                PixelRect {
                    x0: 235,
                    y0: 6,
                    x1: 305,
                    y1: 46,
                },
            );
        }

        let mut rebuilt = Presenter::default();
        rebuilt.set_frame_size(520, 300);
        TileRenderer::default().composite_into_frame(&mut document, &camera, &mut rebuilt, full);
        assert!(presenter.frame().unwrap().data() == rebuilt.frame().unwrap().data());

        assert!(document.undo(|stroke| renderer.invalidate_bounds(stroke.bounds)));
        renderer.composite_into_frame(&mut document, &camera, &mut presenter, full);
        TileRenderer::default().composite_into_frame(&mut document, &camera, &mut rebuilt, full);
        assert!(presenter.frame().unwrap().data() == rebuilt.frame().unwrap().data());
    }
}
