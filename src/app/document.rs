use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use serde::ser::SerializeSeq;
use serde::{Deserialize, Serialize};
use tiny_skia::{Paint, Path, PathBuilder, Pixmap, Rect, Stroke as SkiaStroke, Transform};

use crate::app::geometry::rdp_simplify;

const DOCUMENT_FILE_MAGIC: [u8; 8] = *b"MCANVAS\0";
const DOCUMENT_FORMAT_VERSION: u16 = 2;
const LEGACY_DOCUMENT_FORMAT_VERSION: u16 = 1;

// Use finer cells for local eraser queries while keeping the raster grid fixed.
const SPATIAL_CELL_WORLD_SIZE: f32 = 256.0;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TileCoord {
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct TileRange {
    pub min: TileCoord,
    pub max: TileCoord,
}

impl TileRange {
    pub fn from_bounds(bounds: [f32; 4], world_size: f32) -> Self {
        Self {
            min: TileCoord {
                x: (bounds[0] / world_size).floor() as i32,
                y: (bounds[1] / world_size).floor() as i32,
            },
            max: TileCoord {
                x: (bounds[2] / world_size).floor() as i32,
                y: (bounds[3] / world_size).floor() as i32,
            },
        }
    }

    pub fn len(self) -> u64 {
        let columns = (i64::from(self.max.x) - i64::from(self.min.x) + 1).max(0) as u64;
        let rows = (i64::from(self.max.y) - i64::from(self.min.y) + 1).max(0) as u64;
        columns.saturating_mul(rows)
    }

    pub fn contains(self, coord: TileCoord) -> bool {
        coord.x >= self.min.x
            && coord.x <= self.max.x
            && coord.y >= self.min.y
            && coord.y <= self.max.y
    }

    pub fn coords(self) -> impl Iterator<Item = TileCoord> {
        (self.min.y..=self.max.y)
            .flat_map(move |y| (self.min.x..=self.max.x).map(move |x| TileCoord { x, y }))
    }
}

fn bounds_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

// Keep unusually wide strokes in a separate list to bound their index cost.
const MAX_INDEX_CELLS: u64 = 64;
const BULK_REMOVAL_MIN_STROKES: usize = 64;

#[derive(Default)]
struct SpatialIndex {
    stroke_ids_by_cell: HashMap<TileCoord, Vec<usize>>,
    wide_strokes: Vec<usize>,
}

#[derive(Default)]
struct BucketMove {
    prune: bool,
    additions: Vec<usize>,
}

impl BucketMove {
    fn apply(self, ids: &mut Vec<usize>, keep: impl FnMut(&usize) -> bool) {
        if self.prune {
            ids.retain(keep);
        }
        if !self.additions.is_empty() {
            ids.extend(self.additions);
            ids.sort_unstable();
        }
    }
}

fn insert_sorted(ids: &mut Vec<usize>, id: usize) {
    if ids.last().is_none_or(|&last| last < id) {
        ids.push(id);
    } else if let Err(index) = ids.binary_search(&id) {
        ids.insert(index, id);
    }
}

fn remove_sorted(ids: &mut Vec<usize>, id: usize) {
    if let Ok(index) = ids.binary_search(&id) {
        ids.remove(index);
    }
}

impl SpatialIndex {
    fn insert(&mut self, id: usize, bounds: [f32; 4]) {
        let cells = TileRange::from_bounds(bounds, SPATIAL_CELL_WORLD_SIZE);
        if cells.len() > MAX_INDEX_CELLS {
            insert_sorted(&mut self.wide_strokes, id);
            return;
        }
        for cell in cells.coords() {
            insert_sorted(self.stroke_ids_by_cell.entry(cell).or_default(), id);
        }
    }

    fn remove(&mut self, id: usize, bounds: [f32; 4]) {
        let cells = TileRange::from_bounds(bounds, SPATIAL_CELL_WORLD_SIZE);
        if cells.len() > MAX_INDEX_CELLS {
            remove_sorted(&mut self.wide_strokes, id);
            return;
        }
        for cell in cells.coords() {
            if let std::collections::hash_map::Entry::Occupied(mut entry) =
                self.stroke_ids_by_cell.entry(cell)
            {
                remove_sorted(entry.get_mut(), id);
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }
    }

    fn relocate(&mut self, id: usize, before: [f32; 4], after: [f32; 4]) {
        let old_cells = TileRange::from_bounds(before, SPATIAL_CELL_WORLD_SIZE);
        let new_cells = TileRange::from_bounds(after, SPATIAL_CELL_WORLD_SIZE);
        if old_cells == new_cells
            || (old_cells.len() > MAX_INDEX_CELLS && new_cells.len() > MAX_INDEX_CELLS)
        {
            return;
        }
        self.remove(id, before);
        self.insert(id, after);
    }

    // Batch the index updates for large moves so dense buckets are filtered
    // and sorted once. An unchanged bucket needs no scratch storage.
    fn relocate_group(
        &mut self,
        entries: &[Option<StrokeEntry>],
        previous: impl IntoIterator<Item = (usize, [f32; 4])>,
    ) {
        let mut buckets = HashMap::<TileCoord, BucketMove>::new();
        let mut wide = BucketMove::default();
        for (id, bounds) in previous {
            let old = TileRange::from_bounds(bounds, SPATIAL_CELL_WORLD_SIZE);
            let new = TileRange::from_bounds(
                entries[id]
                    .as_ref()
                    .expect("moved stroke must be live")
                    .stroke
                    .bounds,
                SPATIAL_CELL_WORLD_SIZE,
            );
            if old == new {
                continue;
            }

            let was_wide = old.len() > MAX_INDEX_CELLS;
            let is_wide = new.len() > MAX_INDEX_CELLS;
            if was_wide {
                wide.prune |= !is_wide;
            } else {
                for cell in old.coords().filter(|&cell| is_wide || !new.contains(cell)) {
                    buckets.entry(cell).or_default().prune = true;
                }
            }
            if is_wide {
                if !was_wide {
                    wide.additions.push(id);
                }
            } else {
                for cell in new.coords().filter(|&cell| was_wide || !old.contains(cell)) {
                    buckets.entry(cell).or_default().additions.push(id);
                }
            }
        }

        let cells_for = |id: usize| {
            let stroke = &entries[id]
                .as_ref()
                .expect("indexed stroke must be live")
                .stroke;
            TileRange::from_bounds(stroke.bounds, SPATIAL_CELL_WORLD_SIZE)
        };
        for (cell, change) in buckets {
            let bucket = self.stroke_ids_by_cell.entry(cell).or_default();
            change.apply(bucket, |&id| {
                let cells = cells_for(id);
                cells.len() <= MAX_INDEX_CELLS && cells.contains(cell)
            });
            if bucket.is_empty() {
                self.stroke_ids_by_cell.remove(&cell);
            }
        }
        wide.apply(&mut self.wide_strokes, |&id| {
            cells_for(id).len() > MAX_INDEX_CELLS
        });
    }

    // Removing many selected strokes one at a time would repeatedly shift a
    // dense cell's sorted ID array. Filter each affected bucket once instead.
    fn remove_missing(
        &mut self,
        entries: &[Option<StrokeEntry>],
        bounds: impl Iterator<Item = [f32; 4]>,
    ) {
        let mut affected = HashSet::new();
        let mut has_wide_strokes = false;
        for bounds in bounds {
            let cells = TileRange::from_bounds(bounds, SPATIAL_CELL_WORLD_SIZE);
            if cells.len() > MAX_INDEX_CELLS {
                has_wide_strokes = true;
            } else {
                affected.extend(cells.coords());
            }
        }

        for cell in affected {
            if let std::collections::hash_map::Entry::Occupied(mut bucket) =
                self.stroke_ids_by_cell.entry(cell)
            {
                bucket.get_mut().retain(|&id| entries[id].is_some());
                if bucket.get().is_empty() {
                    bucket.remove();
                }
            }
        }
        if has_wide_strokes {
            self.wide_strokes.retain(|&id| entries[id].is_some());
        }
    }
}

// Geometry and its cached tiny-skia path share one stable document slot.
// Empty slots are tombstones: IDs are their indices and are never reused.
pub struct StrokeEntry {
    pub stroke: VectorStroke,
    path: OnceCell<Path>,
}

impl StrokeEntry {
    pub fn path(&self) -> &Path {
        // Strokes without a cached path build one when they are first drawn.
        self.path.get_or_init(|| {
            self.stroke
                .build_render_path()
                .expect("stroke path geometry was validated before insertion")
        })
    }
}

// Erased strokes are stored together because one eraser gesture can remove
// many of them. `held == None` means the document owns the stroke; `Some(entry)`
// means this history record owns it.
struct StrokeChange {
    id: usize,
    held: Option<StrokeEntry>,
}

struct MovedStroke {
    id: usize,
    // Keep exact coordinates for history. Adding an inverse float offset
    // can round differently. Raster paths are rebuilt lazily when needed.
    other_position: VectorStroke,
}

struct PastedStrokes {
    first_id: usize,
    count: usize,
    held: Vec<StrokeEntry>,
}

struct VerticalMove {
    ids: Vec<usize>,
    // Store only the changed coordinate of each point, packed across strokes.
    // Swapping the exact values prevents roundoff when undoing and redoing.
    other_y: Vec<f32>,
}

#[derive(Clone, Copy)]
pub enum EditRegion {
    Source,
    Destination,
}

// Keep the common one-stroke drawing edit compact: it stores only an ID while
// the stroke is live, and allocates a Box only while the stroke is undone.
// Erasing remains one grouped edit with a Vec of all affected strokes.
enum Edit {
    StrokeAdded {
        id: usize,
        held: Option<Box<StrokeEntry>>,
    },
    StrokesErased {
        changes: Vec<StrokeChange>,
    },
    StrokesDeleted {
        changes: Vec<StrokeChange>,
    },
    StrokesPasted(Box<PastedStrokes>),
    StrokesMoved(Vec<MovedStroke>),
    SpaceInserted(Box<VerticalMove>),
    StrokesRecolored {
        previous_colors: Vec<(usize, [u8; 4])>,
    },
}

#[derive(Default)]
pub struct Document {
    // Insertion order is draw order. Tombstones preserve stable IDs and z-order.
    // Slots are not reused or compacted in-memory. Serialization omits tombstones;
    // a future loader can assign compact IDs while rebuilding runtime structures.
    entries: Vec<Option<StrokeEntry>>,
    live_count: usize,
    spatial_index: SpatialIndex,
    query_stroke_ids: Vec<usize>,
    undo_stack: Vec<Edit>,
    redo_stack: Vec<Edit>,
    // Eraser movement removes strokes incrementally, but the complete gesture
    // is committed as one history edit when the gesture ends.
    active_erase: Option<Vec<StrokeChange>>,
}

impl Document {
    // Return the union of all live stroke bounds. Stroke bounds already include
    // brush padding, so the overview fit includes the full visible geometry.
    pub fn content_bounds(&self) -> Option<[f32; 4]> {
        let mut bounds: Option<[f32; 4]> = None;
        for entry in self.entries.iter().flatten() {
            let stroke_bounds = entry.stroke.bounds;
            bounds = Some(match bounds {
                None => stroke_bounds,
                Some(current) => [
                    current[0].min(stroke_bounds[0]),
                    current[1].min(stroke_bounds[1]),
                    current[2].max(stroke_bounds[2]),
                    current[3].max(stroke_bounds[3]),
                ],
            });
        }
        bounds
    }

    pub fn live_entries(&self) -> impl Iterator<Item = &StrokeEntry> {
        self.entries.iter().flatten()
    }

    // Append a user-created stroke and record it as one undoable edit.
    pub fn append_stroke(&mut self, stroke: VectorStroke, path: Path) -> (usize, [f32; 4]) {
        self.finish_erase();
        let (stroke_id, bounds) = self.append_stroke_untracked(stroke, OnceCell::from(path));
        self.commit_edit(Edit::StrokeAdded {
            id: stroke_id,
            held: None,
        });
        (stroke_id, bounds)
    }

    pub fn paste_strokes(&mut self, strokes: Vec<VectorStroke>) -> std::ops::Range<usize> {
        self.finish_erase();
        let first_id = self.entries.len();
        let count = strokes.len();
        if count != 0 {
            self.entries.reserve(count);
            for stroke in strokes {
                self.append_stroke_untracked(stroke, OnceCell::new());
            }
            self.commit_edit(Edit::StrokesPasted(Box::new(PastedStrokes {
                first_id,
                count,
                held: Vec::new(),
            })));
        }
        first_id..self.entries.len()
    }

    pub fn move_strokes(
        &mut self,
        ids: &[usize],
        offset: [f32; 2],
        on_move: impl FnMut(&VectorStroke, &VectorStroke),
    ) -> bool {
        if ids.is_empty() || offset == [0.0, 0.0] || self.active_erase.is_some() {
            return false;
        }
        debug_assert!(
            ids.windows(2).all(|pair| pair[0] < pair[1]),
            "expected ordered, unique selection IDs"
        );
        // Validate the entire move before changing the document or its index.
        let mut moved = Vec::with_capacity(ids.len());
        for &id in ids {
            let Some(other_position) = self.stroke(id).and_then(|stroke| stroke.translated(offset))
            else {
                return false;
            };
            moved.push(MovedStroke { id, other_position });
        }
        self.swap_stroke_positions(&mut moved, on_move);
        self.commit_edit(Edit::StrokesMoved(moved));
        true
    }

    fn swap_stroke_positions(
        &mut self,
        moved: &mut [MovedStroke],
        mut on_move: impl FnMut(&VectorStroke, &VectorStroke),
    ) {
        let bulk = moved.len() >= BULK_REMOVAL_MIN_STROKES;
        for change in moved.iter_mut() {
            let entry = self.entries[change.id]
                .as_mut()
                .expect("moved stroke must be live");
            std::mem::swap(&mut entry.stroke, &mut change.other_position);
            entry.path.take();
            if !bulk {
                self.spatial_index.relocate(
                    change.id,
                    change.other_position.bounds,
                    entry.stroke.bounds,
                );
            }
            on_move(&change.other_position, &entry.stroke);
        }
        if bulk {
            self.spatial_index.relocate_group(
                &self.entries,
                moved
                    .iter()
                    .map(|change| (change.id, change.other_position.bounds)),
            );
        }
    }

    pub fn gap_is_crossed(&self, [left, right]: [f32; 2], y: f32) -> bool {
        let crosses = |&id| {
            let [x0, y0, x1, y1] = self.stroke(id).expect("indexed stroke must be live").bounds;
            x0 < right && x1 > left && y0 < y && y1 > y
        };
        let row = TileRange::from_bounds([left, y, right, y], SPATIAL_CELL_WORLD_SIZE);
        let buckets = &self.spatial_index.stroke_ids_by_cell;
        let crosses_cell = if row.len() > MAX_INDEX_CELLS && row.len() > buckets.len() as u64 {
            buckets
                .iter()
                .any(|(&cell, bucket)| row.contains(cell) && bucket.iter().any(crosses))
        } else {
            row.coords().any(|cell| {
                buckets
                    .get(&cell)
                    .is_some_and(|bucket| bucket.iter().any(crosses))
            })
        };
        crosses_cell || self.spatial_index.wide_strokes.iter().any(crosses)
    }

    // Visit occupied cells only, choosing a single cell per stroke to keep
    // scratch memory proportional to the strokes the cut actually moves.
    pub fn strokes_below_gap(&self, [left, right]: [f32; 2], y: f32) -> Option<Vec<usize>> {
        let area = TileRange::from_bounds([left, y, right, f32::MAX], SPATIAL_CELL_WORLD_SIZE);
        let mut ids = Vec::new();
        let mut visit = |id, [x0, y0, x1, y1]: [f32; 4]| {
            if x0 >= right || x1 <= left || y1 <= y {
                return Some(());
            }
            if y0 < y || x0 < left || x1 > right {
                return None;
            }
            ids.push(id);
            Some(())
        };

        for (&cell, bucket) in &self.spatial_index.stroke_ids_by_cell {
            if !area.contains(cell) {
                continue;
            }
            for &id in bucket {
                let bounds = self.stroke(id).expect("indexed stroke must be live").bounds;
                let cells = TileRange::from_bounds(bounds, SPATIAL_CELL_WORLD_SIZE);
                let first = TileCoord {
                    x: cells.min.x.max(area.min.x),
                    y: cells.min.y.max(area.min.y),
                };
                if cell == first {
                    visit(id, bounds)?;
                }
            }
        }
        for &id in &self.spatial_index.wide_strokes {
            visit(
                id,
                self.stroke(id).expect("indexed stroke must be live").bounds,
            )?;
        }
        ids.sort_unstable();
        Some(ids)
    }

    pub fn insert_space(
        &mut self,
        ids: Vec<usize>,
        dy: f32,
        on_change: impl FnMut(&VectorStroke, EditRegion),
    ) -> bool {
        if ids.is_empty() || !dy.is_finite() || dy <= 0.0 || self.active_erase.is_some() {
            return false;
        }
        let coordinate_count = ids
            .iter()
            .map(|&id| {
                self.stroke(id)
                    .expect("gap plan must refer to a live stroke")
                    .vertical_coordinate_count()
            })
            .sum();
        let mut edit = VerticalMove {
            ids,
            other_y: Vec::with_capacity(coordinate_count),
        };
        for &id in &edit.ids {
            let stroke = self
                .stroke(id)
                .expect("gap plan must refer to a live stroke");
            let mut min_y = f32::INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for (index, y) in stroke.vertical_coordinates().enumerate() {
                let y = y + dy;
                if !y.is_finite() {
                    return false;
                }
                if index >= 2 {
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
                edit.other_y.push(y);
            }
            if !(max_y - min_y).is_finite() {
                return false;
            }
        }
        self.swap_vertical_positions(&mut edit, on_change);
        self.commit_edit(Edit::SpaceInserted(Box::new(edit)));
        true
    }

    fn swap_vertical_positions(
        &mut self,
        edit: &mut VerticalMove,
        mut on_change: impl FnMut(&VectorStroke, EditRegion),
    ) {
        let bulk = edit.ids.len() >= BULK_REMOVAL_MIN_STROKES;
        let mut coordinates = edit.other_y.iter_mut();
        for &id in &edit.ids {
            let entry = self.entries[id]
                .as_mut()
                .expect("shifted stroke must be live");
            let before = entry.stroke.bounds;
            on_change(&entry.stroke, EditRegion::Source);
            for y in entry.stroke.vertical_coordinates_mut() {
                std::mem::swap(y, coordinates.next().expect("missing history coordinate"));
            }
            if !bulk {
                self.spatial_index.relocate(id, before, entry.stroke.bounds);
            }
            entry.path.take();
            on_change(&entry.stroke, EditRegion::Destination);
        }
        if bulk {
            let mut start = 0;
            let previous = edit.ids.iter().map(|&id| {
                let stroke = &self.entries[id]
                    .as_ref()
                    .expect("shifted stroke must be live")
                    .stroke;
                let [left, _, right, _] = stroke.bounds;
                let bounds = [left, edit.other_y[start], right, edit.other_y[start + 1]];
                start += stroke.vertical_coordinate_count();
                (id, bounds)
            });
            self.spatial_index.relocate_group(&self.entries, previous);
        }
    }

    pub fn recolor_strokes(
        &mut self,
        ids: &[usize],
        [red, green, blue]: [u8; 3],
        mut on_change: impl FnMut(&VectorStroke),
    ) -> bool {
        let mut previous_colors = Vec::new();
        for &id in ids {
            let Some(entry) = self.entries.get_mut(id).and_then(Option::as_mut) else {
                continue;
            };
            let old = entry.stroke.color;
            let new = [red, green, blue, old[3]];
            if old != new {
                previous_colors.push((id, old));
                entry.stroke.color = new;
                on_change(&entry.stroke);
            }
        }
        if previous_colors.is_empty() {
            return false;
        }
        self.commit_edit(Edit::StrokesRecolored { previous_colors });
        true
    }

    pub fn stroke(&self, id: usize) -> Option<&VectorStroke> {
        Some(&self.entries.get(id)?.as_ref()?.stroke)
    }

    // Loading a document must not populate the interactive undo history.
    fn append_stroke_untracked(
        &mut self,
        stroke: VectorStroke,
        path: OnceCell<Path>,
    ) -> (usize, [f32; 4]) {
        let bounds = stroke.bounds;
        let stroke_id = self.entries.len();
        self.entries.push(Some(StrokeEntry { stroke, path }));
        self.spatial_index.insert(stroke_id, bounds);
        self.live_count += 1;
        (stroke_id, bounds)
    }

    fn commit_edit(&mut self, edit: Edit) {
        if matches!(&edit, Edit::StrokesErased { changes } if changes.is_empty()) {
            return;
        }
        self.undo_stack.push(edit);
        // A new edit after undo creates a new history branch.
        self.redo_stack.clear();
    }

    pub fn stroke_render_data(&self, stroke_id: usize) -> Option<(&VectorStroke, &Path)> {
        let entry = self.entries.get(stroke_id)?.as_ref()?;
        Some((&entry.stroke, entry.path()))
    }

    pub fn for_each_stroke_intersecting<F>(&mut self, bounds: [f32; 4], mut visit: F)
    where
        F: FnMut(usize, &StrokeEntry),
    {
        let cells = TileRange::from_bounds(bounds, SPATIAL_CELL_WORLD_SIZE);
        let entries = &self.entries;
        let hits = |id: usize| {
            entries[id]
                .as_ref()
                .filter(|entry| bounds_overlap(entry.stroke.bounds, bounds))
        };

        // Small eraser moves typically stay in one cell. IDs within each
        // bucket already follow drawing order, including after undo and redo.
        if cells.len() == 1 && self.spatial_index.wide_strokes.is_empty() {
            if let Some(ids) = self.spatial_index.stroke_ids_by_cell.get(&cells.min) {
                for &id in ids {
                    if let Some(entry) = hits(id) {
                        visit(id, entry);
                    }
                }
            }
            return;
        }

        // A wide query can cover more empty space than the entire index.
        if cells.len() > MAX_INDEX_CELLS
            && cells.len() > self.spatial_index.stroke_ids_by_cell.len() as u64
        {
            for id in 0..entries.len() {
                if let Some(entry) = hits(id) {
                    visit(id, entry);
                }
            }
            return;
        }

        let ids = &mut self.query_stroke_ids;
        ids.clear();
        ids.extend(
            self.spatial_index
                .wide_strokes
                .iter()
                .copied()
                .filter(|&id| hits(id).is_some()),
        );
        for cell in cells.coords() {
            if let Some(cell_ids) = self.spatial_index.stroke_ids_by_cell.get(&cell) {
                ids.extend(cell_ids.iter().copied().filter(|&id| hits(id).is_some()));
            }
        }
        ids.sort_unstable();
        ids.dedup();

        for &id in ids.iter() {
            let entry = entries[id].as_ref().expect("indexed stroke must be live");
            visit(id, entry);
        }
    }

    // A pick query covers only a few cells. Search their ordered buckets from
    // the end and stop once the remaining strokes are below the best hit.
    pub fn pick_topmost_stroke(
        &self,
        bounds: [f32; 4],
        mut touches: impl FnMut(&VectorStroke) -> bool,
    ) -> Option<(usize, [f32; 4])> {
        let mut top = None;
        let mut visit_bucket = |ids: &[usize]| {
            for &id in ids.iter().rev() {
                if top.is_some_and(|(best, _)| id <= best) {
                    break;
                }
                let stroke = &self.entries[id]
                    .as_ref()
                    .expect("indexed stroke must be live")
                    .stroke;
                if bounds_overlap(stroke.bounds, bounds) && touches(stroke) {
                    top = Some((id, stroke.bounds));
                    break;
                }
            }
        };
        let cells = TileRange::from_bounds(bounds, SPATIAL_CELL_WORLD_SIZE);
        for cell in cells.coords() {
            if let Some(ids) = self.spatial_index.stroke_ids_by_cell.get(&cell) {
                visit_bucket(ids);
            }
        }
        visit_bucket(&self.spatial_index.wide_strokes);
        top
    }

    // Begin one grouped eraser gesture. Individual pointer movements can then
    // add removed strokes to the same edit without creating many undo steps.
    pub fn begin_erase(&mut self) {
        self.finish_erase();
        self.active_erase = Some(Vec::new());
    }

    // Remove the hit strokes while retaining their complete entries in history.
    // The returned bounds let the renderer invalidate only affected tiles.
    pub fn erase_strokes(&mut self, removed_ids: &[usize]) -> Vec<[f32; 4]> {
        if removed_ids.is_empty() {
            return Vec::new();
        }

        let mut changes = if self.active_erase.is_none() {
            Some(Vec::with_capacity(removed_ids.len()))
        } else {
            None
        };
        let mut removed_bounds = Vec::with_capacity(removed_ids.len());

        for &stroke_id in removed_ids {
            let Some(entry) = self.entries.get_mut(stroke_id).and_then(Option::take) else {
                continue;
            };
            self.spatial_index.remove(stroke_id, entry.stroke.bounds);
            self.live_count -= 1;
            removed_bounds.push(entry.stroke.bounds);
            let change = StrokeChange {
                id: stroke_id,
                held: Some(entry),
            };

            if let Some(active_erase) = self.active_erase.as_mut() {
                active_erase.push(change);
            } else if let Some(changes) = changes.as_mut() {
                changes.push(change);
            }
        }

        if let Some(changes) = changes {
            // Also support one-shot erasures outside an explicit pointer gesture.
            if !changes.is_empty() {
                self.commit_edit(Edit::StrokesErased { changes });
            }
        }

        removed_bounds
    }

    pub fn delete_selected_strokes(&mut self, ids: &[usize]) -> bool {
        self.finish_erase();
        let bulk_removal = ids.len() >= BULK_REMOVAL_MIN_STROKES;
        let changes: Vec<_> = ids
            .iter()
            .filter_map(|&id| {
                let entry = if bulk_removal {
                    self.entries.get_mut(id)?.take()?
                } else {
                    self.take_stroke_entry(id)?
                };
                Some(StrokeChange {
                    id,
                    held: Some(entry),
                })
            })
            .collect();

        if changes.is_empty() {
            return false;
        }
        if bulk_removal {
            self.live_count -= changes.len();
            self.spatial_index.remove_missing(
                &self.entries,
                changes
                    .iter()
                    .filter_map(|change| change.held.as_ref().map(|entry| entry.stroke.bounds)),
            );
        }
        self.commit_edit(Edit::StrokesDeleted { changes });
        true
    }

    // Finish the grouped eraser edit. Returns true when it contained at least
    // one actual removal and therefore created an undo step.
    pub fn finish_erase(&mut self) -> bool {
        let Some(changes) = self.active_erase.take() else {
            return false;
        };
        let changed = !changes.is_empty();
        if changed {
            self.commit_edit(Edit::StrokesErased { changes });
        }
        changed
    }

    fn restore_stroke_entry(&mut self, stroke_id: usize, entry: StrokeEntry) {
        let bounds = entry.stroke.bounds;
        let slot = self
            .entries
            .get_mut(stroke_id)
            .expect("history stroke ID must remain within the document entries");
        debug_assert!(
            slot.is_none(),
            "history must not restore over a live stroke"
        );
        *slot = Some(entry);
        self.spatial_index.insert(stroke_id, bounds);
        self.live_count += 1;
    }

    fn take_stroke_entry(&mut self, stroke_id: usize) -> Option<StrokeEntry> {
        let entry = self.entries.get_mut(stroke_id)?.take()?;
        self.spatial_index.remove(stroke_id, entry.stroke.bounds);
        self.live_count -= 1;
        Some(entry)
    }

    // Toggle an edit between the document and its history record. The callback
    // observes each stroke before ownership moves so the application can
    // calculate screen-space damage without cloning stroke geometry.
    fn toggle_edit<F>(&mut self, edit: &mut Edit, on_change: &mut F)
    where
        F: FnMut(&VectorStroke, EditRegion),
    {
        match edit {
            Edit::StrokeAdded { id, held } => {
                if let Some(entry) = held.take() {
                    on_change(&entry.stroke, EditRegion::Source);
                    self.restore_stroke_entry(*id, *entry);
                } else {
                    let entry = self
                        .take_stroke_entry(*id)
                        .expect("history stroke must be present in its document slot");
                    on_change(&entry.stroke, EditRegion::Source);
                    *held = Some(Box::new(entry));
                }
            }
            Edit::StrokesDeleted { changes }
                if changes.len() >= BULK_REMOVAL_MIN_STROKES && changes[0].held.is_none() =>
            {
                for change in changes.iter_mut() {
                    let entry = self.entries[change.id]
                        .take()
                        .expect("deleted stroke must be live");
                    on_change(&entry.stroke, EditRegion::Source);
                    change.held = Some(entry);
                }
                self.live_count -= changes.len();
                self.spatial_index.remove_missing(
                    &self.entries,
                    changes
                        .iter()
                        .filter_map(|change| change.held.as_ref().map(|entry| entry.stroke.bounds)),
                );
            }
            Edit::StrokesErased { changes } | Edit::StrokesDeleted { changes } => {
                for change in changes {
                    if let Some(entry) = change.held.take() {
                        on_change(&entry.stroke, EditRegion::Source);
                        self.restore_stroke_entry(change.id, entry);
                    } else {
                        let entry = self
                            .take_stroke_entry(change.id)
                            .expect("history stroke must be present in its document slot");
                        on_change(&entry.stroke, EditRegion::Source);
                        change.held = Some(entry);
                    }
                }
            }
            Edit::StrokesPasted(paste) => {
                let ids = paste.first_id..paste.first_id + paste.count;
                if paste.held.is_empty() {
                    paste.held.reserve_exact(paste.count);
                    let bulk_removal = paste.count >= BULK_REMOVAL_MIN_STROKES;
                    for id in ids {
                        let entry = if bulk_removal {
                            self.entries[id].take()
                        } else {
                            self.take_stroke_entry(id)
                        }
                        .expect("pasted stroke must be live");
                        on_change(&entry.stroke, EditRegion::Source);
                        paste.held.push(entry);
                    }
                    if bulk_removal {
                        self.live_count -= paste.count;
                        self.spatial_index.remove_missing(
                            &self.entries,
                            paste.held.iter().map(|entry| entry.stroke.bounds),
                        );
                    }
                } else {
                    for (id, entry) in ids.zip(std::mem::take(&mut paste.held)) {
                        on_change(&entry.stroke, EditRegion::Source);
                        self.restore_stroke_entry(id, entry);
                    }
                }
            }
            Edit::StrokesMoved(moved) => {
                self.swap_stroke_positions(moved, |before, after| {
                    on_change(before, EditRegion::Source);
                    on_change(after, EditRegion::Destination);
                });
            }
            Edit::SpaceInserted(shift) => self.swap_vertical_positions(shift, on_change),
            Edit::StrokesRecolored { previous_colors } => {
                for (id, previous) in previous_colors {
                    let entry = self.entries[*id]
                        .as_mut()
                        .expect("recolored stroke must be live");
                    std::mem::swap(&mut entry.stroke.color, previous);
                    on_change(&entry.stroke, EditRegion::Source);
                }
            }
        }
    }

    pub fn selection_history_stroke_count(&self, redo: bool) -> usize {
        let stack = if redo {
            &self.redo_stack
        } else {
            &self.undo_stack
        };
        match stack.last() {
            Some(Edit::StrokesDeleted { changes }) => changes.len(),
            Some(Edit::StrokesPasted(paste)) => paste.count,
            Some(Edit::StrokesMoved(moved)) => moved.len(),
            Some(Edit::SpaceInserted(shift)) => shift.ids.len(),
            Some(Edit::StrokesRecolored { previous_colors }) => previous_colors.len(),
            _ => 0,
        }
    }

    pub fn undo(&mut self, on_change: impl FnMut(&VectorStroke)) -> bool {
        self.apply_history(false, visit_changed_strokes(on_change))
    }

    pub fn redo(&mut self, on_change: impl FnMut(&VectorStroke)) -> bool {
        self.apply_history(true, visit_changed_strokes(on_change))
    }

    pub fn apply_history(
        &mut self,
        redo: bool,
        mut on_change: impl FnMut(&VectorStroke, EditRegion),
    ) -> bool {
        if self.active_erase.is_some() {
            return false;
        }
        let source = if redo {
            &mut self.redo_stack
        } else {
            &mut self.undo_stack
        };
        let Some(mut edit) = source.pop() else {
            return false;
        };
        self.toggle_edit(&mut edit, &mut on_change);
        let destination = if redo {
            &mut self.undo_stack
        } else {
            &mut self.redo_stack
        };
        destination.push(edit);
        true
    }

    // Serialize persistent vector geometry and the current Writing-mode viewport
    // centre. Runtime paths, spatial-index structures, query scratch buffers, and
    // tombstones are deliberately omitted. The viewport is captured only when
    // an ordinary save is already happening; camera movement never triggers one.
    pub fn serialize_for_save(&self, view_center: [f32; 2]) -> Result<Vec<u8>, postcard::Error> {
        let snapshot = PersistedDocument {
            magic: DOCUMENT_FILE_MAGIC,
            version: DOCUMENT_FORMAT_VERSION,
            view_center,
            strokes: LiveStrokeSequence(self),
        };
        postcard::to_allocvec(&snapshot)
    }

    // Rebuild the spatial index from persisted vector geometry.
    // Version 1 documents did not contain a viewport centre, so they retain the
    // original default camera position until their next save upgrades the file.
    // Any invalid stroke rejects the complete document rather than silently
    // dropping data and later autosaving an incomplete replacement.
    pub fn deserialize_from_bytes(bytes: &[u8]) -> Result<(Self, Option<[f32; 2]>), String> {
        // Read the fixed header separately so a future format version can be
        // rejected before attempting to interpret its potentially different body.
        let (header, body) = postcard::take_from_bytes::<PersistedDocumentHeader>(bytes)
            .map_err(|error| format!("invalid document header: {error}"))?;

        if header.magic != DOCUMENT_FILE_MAGIC {
            return Err("file is not a MathCanvas document (invalid magic header)".to_owned());
        }

        let (view_center, stroke_bytes) = match header.version {
            LEGACY_DOCUMENT_FORMAT_VERSION => (None, body),
            DOCUMENT_FORMAT_VERSION => {
                let (view_center, remaining) = postcard::take_from_bytes::<[f32; 2]>(body)
                    .map_err(|error| format!("invalid document data: {error}"))?;
                if !view_center.into_iter().all(f32::is_finite) {
                    return Err("document contains a non-finite viewport centre".to_owned());
                }
                (Some(view_center), remaining)
            }
            version => {
                return Err(format!(
                    "unsupported MathCanvas document version {} (this build supports {} and {})",
                    version, LEGACY_DOCUMENT_FORMAT_VERSION, DOCUMENT_FORMAT_VERSION
                ));
            }
        };

        // Postcard prefixes a sequence with a varint length. Decode directly
        // into the document to avoid keeping a second stroke array alive.
        let (stroke_count, mut remaining) = postcard::take_from_bytes::<usize>(stroke_bytes)
            .map_err(|error| format!("invalid document data: {error}"))?;
        // Each valid stroke has seven f32s, four color bytes, a sequence
        // length byte and at least one segment of six f32s.
        const MIN_STROKE_BYTES: usize = 13 * size_of::<f32>() + 5;
        if stroke_count > remaining.len() / MIN_STROKE_BYTES {
            return Err("invalid document data: truncated stroke sequence".to_owned());
        }

        let mut document = Self {
            entries: Vec::with_capacity(stroke_count),
            ..Self::default()
        };
        for index in 1..=stroke_count {
            let (stroke, tail) = postcard::take_from_bytes::<VectorStroke>(remaining)
                .map_err(|error| format!("invalid stroke {index}: {error}"))?;
            remaining = tail;
            validate_persisted_stroke(&stroke)
                .map_err(|error| format!("invalid stroke {index}: {error}"))?;
            document.append_stroke_untracked(stroke, OnceCell::new());
        }

        if !remaining.is_empty() {
            return Err("document contains unexpected trailing data".to_owned());
        }

        Ok((document, view_center))
    }
}

fn visit_changed_strokes(
    mut visit: impl FnMut(&VectorStroke),
) -> impl FnMut(&VectorStroke, EditRegion) {
    move |stroke, _| visit(stroke)
}

// A borrowed Serde sequence avoids building a second Vec of stroke references
// before serializing. Postcard allocates only the actual output byte buffer.
struct LiveStrokeSequence<'a>(&'a Document);

impl Serialize for LiveStrokeSequence<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut sequence = serializer.serialize_seq(Some(self.0.live_count))?;
        for entry in self.0.live_entries() {
            sequence.serialize_element(&entry.stroke)?;
        }
        sequence.end()
    }
}

#[derive(Serialize)]
struct PersistedDocument<'a> {
    magic: [u8; 8],
    version: u16,
    view_center: [f32; 2],
    strokes: LiveStrokeSequence<'a>,
}

#[derive(Deserialize)]
struct PersistedDocumentHeader {
    magic: [u8; 8],
    version: u16,
}

fn validate_persisted_stroke(stroke: &VectorStroke) -> Result<(), &'static str> {
    let [min_x, min_y, max_x, max_y] = stroke.bounds;
    if ![
        min_x,
        min_y,
        max_x,
        max_y,
        stroke.width,
        stroke.start[0],
        stroke.start[1],
    ]
    .into_iter()
    .all(|value| value.is_finite())
    {
        return Err("contains non-finite coordinates or width");
    }
    if min_x > max_x || min_y > max_y {
        return Err("has inverted bounds");
    }
    if stroke.width <= 0.0 {
        return Err("has a non-positive stroke width");
    }
    if stroke.segments.is_empty() {
        return Err("contains no curve segments");
    }

    let [mut left, mut top] = stroke.start;
    let [mut right, mut bottom] = stroke.start;
    for segment in &stroke.segments {
        for [x, y] in [segment.ctrl1, segment.ctrl2, segment.end] {
            if !x.is_finite() || !y.is_finite() {
                return Err("contains non-finite curve coordinates");
            }
            left = left.min(x);
            top = top.min(y);
            right = right.max(x);
            bottom = bottom.max(y);
        }
    }

    // PathBuilder checks the control-point bounds, including width/height
    // overflow. Check those bounds now without allocating the render path.
    if Rect::from_ltrb(left, top, right, bottom).is_none() {
        return Err("contains invalid render path bounds");
    }

    Ok(())
}

// --- Serializable Vector Data Model ---
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CubicSegment {
    pub ctrl1: [f32; 2],
    pub ctrl2: [f32; 2],
    pub end: [f32; 2],
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct VectorStroke {
    pub bounds: [f32; 4], // [min_x, min_y, max_x, max_y] in world space
    pub width: f32,
    pub color: [u8; 4],
    pub start: [f32; 2],
    pub segments: Vec<CubicSegment>,
}

impl VectorStroke {
    fn vertical_coordinate_count(&self) -> usize {
        3 + self.segments.len() * 3
    }

    fn vertical_coordinates(&self) -> impl Iterator<Item = f32> + '_ {
        [self.bounds[1], self.bounds[3], self.start[1]]
            .into_iter()
            .chain(
                self.segments
                    .iter()
                    .flat_map(|segment| [segment.ctrl1[1], segment.ctrl2[1], segment.end[1]]),
            )
    }

    fn vertical_coordinates_mut(&mut self) -> impl Iterator<Item = &mut f32> {
        let [_, top, _, bottom] = &mut self.bounds;
        [top, bottom, &mut self.start[1]]
            .into_iter()
            .chain(self.segments.iter_mut().flat_map(|segment| {
                [
                    &mut segment.ctrl1[1],
                    &mut segment.ctrl2[1],
                    &mut segment.end[1],
                ]
            }))
    }

    pub fn translated(&self, offset: [f32; 2]) -> Option<Self> {
        fn translate(point: &mut [f32; 2], offset: [f32; 2]) {
            point[0] += offset[0];
            point[1] += offset[1];
        }

        let mut stroke = self.clone();
        let [dx, dy] = offset;
        let [left, top, right, bottom] = stroke.bounds;
        stroke.bounds = [left + dx, top + dy, right + dx, bottom + dy];
        translate(&mut stroke.start, offset);
        for segment in &mut stroke.segments {
            translate(&mut segment.ctrl1, offset);
            translate(&mut segment.ctrl2, offset);
            translate(&mut segment.end, offset);
        }
        validate_persisted_stroke(&stroke).ok()?;
        Some(stroke)
    }

    pub fn from_raw_points(
        raw: &[[f32; 2]],
        width: f32,
        color: [u8; 4],
        epsilon: f32,
    ) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        let pts = rdp_simplify(raw, epsilon);
        if pts.len() == 1 {
            let p = pts[0];
            return Some(Self {
                bounds: [p[0] - width, p[1] - width, p[0] + width, p[1] + width],
                width,
                color,
                start: p,
                segments: vec![CubicSegment {
                    ctrl1: p,
                    ctrl2: p,
                    end: [p[0] + 0.01, p[1] + 0.01],
                }],
            });
        }

        // Preserve sharp corners (> 65 degrees) for math symbols (+, =, sqrt)
        let mut corners = vec![0];
        for i in 1..pts.len() - 1 {
            let v1 = [pts[i][0] - pts[i - 1][0], pts[i][1] - pts[i - 1][1]];
            let v2 = [pts[i + 1][0] - pts[i][0], pts[i + 1][1] - pts[i][1]];
            let len1 = (v1[0] * v1[0] + v1[1] * v1[1]).sqrt();
            let len2 = (v2[0] * v2[0] + v2[1] * v2[1]).sqrt();
            if len1 > 1e-4 && len2 > 1e-4 {
                let cos_angle = ((v1[0] * v2[0] + v1[1] * v2[1]) / (len1 * len2)).clamp(-1.0, 1.0);
                if cos_angle.acos() > 65.0_f32.to_radians() {
                    corners.push(i);
                }
            }
        }
        corners.push(pts.len() - 1);

        let mut segments = Vec::with_capacity(pts.len() - 1);
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;

        for p in &pts {
            min_x = min_x.min(p[0]);
            min_y = min_y.min(p[1]);
            max_x = max_x.max(p[0]);
            max_y = max_y.max(p[1]);
        }

        for pair in corners.windows(2) {
            let sub = &pts[pair[0]..=pair[1]];
            for i in 0..sub.len() - 1 {
                let p0 = if i == 0 { sub[0] } else { sub[i - 1] };
                let p1 = sub[i];
                let p2 = sub[i + 1];
                let p3 = if i + 2 >= sub.len() {
                    sub[i + 1]
                } else {
                    sub[i + 2]
                };

                let ctrl1 = [p1[0] + (p2[0] - p0[0]) / 6.0, p1[1] + (p2[1] - p0[1]) / 6.0];
                let ctrl2 = [p2[0] - (p3[0] - p1[0]) / 6.0, p2[1] - (p3[1] - p1[1]) / 6.0];

                for c in [ctrl1, ctrl2, p2] {
                    min_x = min_x.min(c[0]);
                    min_y = min_y.min(c[1]);
                    max_x = max_x.max(c[0]);
                    max_y = max_y.max(c[1]);
                }

                segments.push(CubicSegment {
                    ctrl1,
                    ctrl2,
                    end: p2,
                });
            }
        }

        let pad = width * 1.5;
        Some(Self {
            bounds: [min_x - pad, min_y - pad, max_x + pad, max_y + pad],
            width,
            color,
            start: pts[0],
            segments,
        })
    }

    pub fn build_render_path(&self) -> Option<Path> {
        let mut pb =
            PathBuilder::with_capacity(self.segments.len() + 1, self.segments.len() * 3 + 1);

        pb.move_to(self.start[0], self.start[1]);

        for seg in &self.segments {
            pb.cubic_to(
                seg.ctrl1[0],
                seg.ctrl1[1],
                seg.ctrl2[0],
                seg.ctrl2[1],
                seg.end[0],
                seg.end[1],
            );
        }

        pb.finish()
    }

    pub fn draw_to_pixmap(&self, path: &Path, pixmap: &mut Pixmap, transform: Transform) {
        let mut paint = Paint::default();

        paint.set_color_rgba8(self.color[0], self.color[1], self.color[2], self.color[3]);

        paint.anti_alias = true;

        let stroke = SkiaStroke {
            width: self.width,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        };

        pixmap.stroke_path(path, &paint, &stroke, transform, None);
    }
}

#[cfg(test)]
mod history_tests {
    use super::{CubicSegment, Document, VectorStroke};

    fn test_stroke(x: f32) -> VectorStroke {
        VectorStroke {
            bounds: [x, 0.0, x + 10.0, 10.0],
            width: 2.0,
            color: [255, 255, 255, 255],
            start: [x, 0.0],
            segments: vec![CubicSegment {
                ctrl1: [x + 3.0, 0.0],
                ctrl2: [x + 7.0, 10.0],
                end: [x + 10.0, 10.0],
            }],
        }
    }

    fn append_test_stroke(document: &mut Document, x: f32) -> usize {
        let stroke = test_stroke(x);
        let path = stroke.build_render_path().expect("test path should build");
        document.append_stroke(stroke, path).0
    }

    #[test]
    fn undo_and_redo_stroke_creation() {
        let mut document = Document::default();
        let id = append_test_stroke(&mut document, 0.0);
        assert!(document.entries[id].is_some());

        let mut changed = 0;
        assert!(document.undo(|_| changed += 1));
        assert!(document.entries[id].is_none());
        assert_eq!(changed, 1);

        assert!(document.redo(|_| changed += 1));
        assert!(document.entries[id].is_some());
        assert_eq!(changed, 2);
    }

    #[test]
    fn one_eraser_gesture_is_one_undoable_edit() {
        let mut document = Document::default();
        let first = append_test_stroke(&mut document, 0.0);
        let second = append_test_stroke(&mut document, 20.0);

        document.begin_erase();
        let removed = document.erase_strokes(&[first, second]);
        assert_eq!(removed.len(), 2);
        assert!(document.finish_erase());
        assert!(document.entries[first].is_none());
        assert!(document.entries[second].is_none());

        let mut restored = 0;
        assert!(document.undo(|_| restored += 1));
        assert_eq!(restored, 2);
        assert!(document.entries[first].is_some());
        assert!(document.entries[second].is_some());

        let mut erased_again = 0;
        assert!(document.redo(|_| erased_again += 1));
        assert_eq!(erased_again, 2);
        assert!(document.entries[first].is_none());
        assert!(document.entries[second].is_none());
    }

    #[test]
    fn a_new_edit_after_undo_discards_redo_history() {
        let mut document = Document::default();
        let original = append_test_stroke(&mut document, 0.0);

        assert!(document.undo(|_| {}));
        let replacement = append_test_stroke(&mut document, 20.0);

        assert!(!document.redo(|_| {}));
        assert!(document.entries[original].is_none());
        assert!(document.entries[replacement].is_some());
    }

    #[test]
    fn mixed_drawing_and_erasing_edits_undo_in_chronological_order() {
        let mut document = Document::default();
        let first = append_test_stroke(&mut document, 0.0);
        let second = append_test_stroke(&mut document, 20.0);

        document.begin_erase();
        document.erase_strokes(&[first]);
        assert!(document.finish_erase());

        let third = append_test_stroke(&mut document, 40.0);

        // Undo the most recent draw, then the erasure, then the earlier draws.
        assert!(document.undo(|_| {}));
        assert!(document.entries[third].is_none());
        assert!(document.undo(|_| {}));
        assert!(document.entries[first].is_some());
        assert!(document.entries[second].is_some());
        assert!(document.undo(|_| {}));
        assert!(document.entries[second].is_none());
        assert!(document.undo(|_| {}));
        assert!(document.entries[first].is_none());

        // Redo replays the same chronological sequence in reverse.
        assert!(document.redo(|_| {}));
        assert!(document.entries[first].is_some());
        assert!(document.redo(|_| {}));
        assert!(document.entries[second].is_some());
        assert!(document.redo(|_| {}));
        assert!(document.entries[first].is_none());
        assert!(document.redo(|_| {}));
        assert!(document.entries[third].is_some());
    }

    #[test]
    fn loaded_documents_start_with_empty_history() {
        let mut document = Document::default();
        append_test_stroke(&mut document, 0.0);

        let bytes = document
            .serialize_for_save([0.0, 0.0])
            .expect("test document should serialize");
        let (mut loaded, _) =
            Document::deserialize_from_bytes(&bytes).expect("test document should deserialize");

        assert_eq!(loaded.live_count, 1);
        let entry = loaded.live_entries().next().unwrap();
        assert!(entry.path.get().is_none());
        assert_eq!(
            entry.path().bounds(),
            entry.stroke.build_render_path().unwrap().bounds()
        );
        assert!(entry.path.get().is_some());
        assert!(!loaded.undo(|_| {}));
    }

    #[test]
    fn spatial_queries_deduplicate_and_preserve_order_after_restoring_strokes() {
        let mut document = Document::default();
        let boundary = super::SPATIAL_CELL_WORLD_SIZE;
        let first = append_test_stroke(&mut document, boundary - 1.0);
        let mut wide = test_stroke(boundary);
        wide.bounds = [-1.0e8, -1.0e8, 1.0e8, 1.0e8];
        let path = wide.build_render_path().unwrap();
        let (second, _) = document.append_stroke(wide, path);
        let third = append_test_stroke(&mut document, boundary);
        append_test_stroke(&mut document, boundary + 30.0);
        let query = |document: &mut Document| {
            let mut ids = Vec::new();
            document.for_each_stroke_intersecting(
                [boundary - 2.0, -2.0, boundary + 2.0, 2.0],
                |id, _| ids.push(id),
            );
            ids
        };
        assert_eq!(query(&mut document), [first, second, third]);
        document.erase_strokes(&[first, second]);
        assert_eq!(query(&mut document), [third]);
        assert!(document.undo(|_| {}));
        assert_eq!(query(&mut document), [first, second, third]);
        assert!(document.redo(|_| {}));
        assert_eq!(query(&mut document), [third]);
    }

    #[test]
    fn legacy_sequence_loads_without_view_center() {
        let strokes = vec![test_stroke(10.0), test_stroke(20.0)];
        let bytes = postcard::to_allocvec(&(
            super::DOCUMENT_FILE_MAGIC,
            super::LEGACY_DOCUMENT_FORMAT_VERSION,
            &strokes,
        ))
        .unwrap();
        let (document, center) = Document::deserialize_from_bytes(&bytes).unwrap();
        assert!(center.is_none());
        assert_eq!(
            document
                .live_entries()
                .map(|entry| entry.stroke.start)
                .collect::<Vec<_>>(),
            strokes
                .iter()
                .map(|stroke| stroke.start)
                .collect::<Vec<_>>()
        );
        assert!(Document::deserialize_from_bytes(&bytes[..bytes.len() - 1]).is_err());
    }

    #[test]
    fn large_move_updates_dense_buckets_and_preserves_draw_order() {
        let mut document = Document::default();
        for _ in 0..128 {
            append_test_stroke(&mut document, 25.25);
        }
        for _ in 0..128 {
            append_test_stroke(&mut document, 537.25);
        }
        let ids = (0..128).collect::<Vec<_>>();
        let source = [0.0, -8.0, 100.0, 8.0];
        let target = [512.0, -8.0, 612.0, 8.0];
        let query = |document: &mut Document, bounds| {
            let mut found = Vec::new();
            document.for_each_stroke_intersecting(bounds, |id, _| found.push(id));
            found
        };
        assert!(document.move_strokes(&ids, [512.0, 0.0], |_, _| {}));
        assert!(query(&mut document, source).is_empty());
        assert_eq!(query(&mut document, target), (0..256).collect::<Vec<_>>());

        assert!(document.undo(|_| {}));
        assert_eq!(query(&mut document, source), ids);
        assert_eq!(query(&mut document, target), (128..256).collect::<Vec<_>>());
        assert!(document.redo(|_| {}));
        assert!(query(&mut document, source).is_empty());
        assert_eq!(query(&mut document, target), (0..256).collect::<Vec<_>>());
    }

    #[test]
    fn invalid_move_leaves_the_document_and_history_unchanged() {
        let mut document = Document::default();
        let first = append_test_stroke(&mut document, 25.0);
        let second = append_test_stroke(&mut document, 5.0e37);
        let before = document.serialize_for_save([0.0; 2]).unwrap();
        assert!(
            !document.move_strokes(&[first, second], [3.0e38, 0.0], |_, _| {
                panic!("an invalid move must not update any strokes");
            })
        );
        assert_eq!(document.serialize_for_save([0.0; 2]).unwrap(), before);
        assert_eq!(document.selection_history_stroke_count(false), 0);
    }

    #[test]
    fn bounded_gap_moves_offscreen_strokes_and_preserves_exact_history() {
        let mut document = Document::default();
        for index in 0..240 {
            let base = test_stroke(if index % 3 == 0 { 350.0 } else { 42.0 });
            let y = if index % 3 == 1 {
                -150.0
            } else {
                5100.13 + index as f32 * 0.1
            };
            let stroke = base.translated([0.0, y]).unwrap();
            let path = stroke.build_render_path().unwrap();
            document.append_stroke(stroke, path);
        }

        // Strokes spread across multiple spatial cells still appear once.
        let ids = (0..240).filter(|index| index % 3 == 2).collect::<Vec<_>>();
        let mut long = test_stroke(60.0).translated([0.0, 5100.0]).unwrap();
        long.bounds[3] = 9000.0;
        let path = long.build_render_path().unwrap();
        let long_id = document.append_stroke(long, path).0;
        let mut expected = ids;
        expected.push(long_id);

        let plan = document.strokes_below_gap([20.0, 320.0], 150.0).unwrap();
        assert_eq!(plan, expected);
        let before = document.serialize_for_save([0.0; 2]).unwrap();
        let count = plan.len();
        let mut changes = 0;
        assert!(document.insert_space(plan, 253.0, |_, _| changes += 1));
        assert_eq!(changes, count * 2);
        let after = document.serialize_for_save([0.0; 2]).unwrap();
        assert_eq!(document.stroke(0).unwrap().start, [350.0, 5100.13]);
        assert_eq!(document.stroke(1).unwrap().start, [42.0, -150.0]);
        assert_eq!(document.stroke(2).unwrap().start[1], 5100.13 + 0.2 + 253.0);
        let mut found = Vec::new();
        document
            .for_each_stroke_intersecting([20.0, 5340.0, 320.0, 5400.0], |id, _| found.push(id));
        assert_eq!(found, expected);

        assert!(document.undo(|_| {}));
        assert_eq!(document.serialize_for_save([0.0; 2]).unwrap(), before);
        assert!(document.redo(|_| {}));
        assert_eq!(document.serialize_for_save([0.0; 2]).unwrap(), after);
    }

    #[test]
    fn gap_rejects_strokes_straddling_the_cut_or_a_side() {
        let mut document = Document::default();
        let stroke = test_stroke(50.0).translated([0.0, 280.0]).unwrap();
        let path = stroke.build_render_path().unwrap();
        let (id, _) = document.append_stroke(stroke, path);
        assert!(document.gap_is_crossed([0.0, 100.0], 281.0));
        assert!(document.strokes_below_gap([0.0, 100.0], 281.0).is_none());
        assert!(!document.gap_is_crossed([0.0, 53.0], 0.0));
        assert!(document.strokes_below_gap([0.0, 53.0], 0.0).is_none());
        assert!(document.strokes_below_gap([53.0, 100.0], 0.0).is_none());
        assert_eq!(
            document.strokes_below_gap([0.0, 100.0], 0.0),
            Some(vec![id])
        );
        assert_eq!(
            document.strokes_below_gap([100.0, 200.0], 0.0),
            Some(vec![])
        );
    }
}
