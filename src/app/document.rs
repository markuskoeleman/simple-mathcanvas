use std::collections::{HashMap, HashSet};

use serde::ser::SerializeSeq;
use serde::{Deserialize, Serialize};
use tiny_skia::{Paint, Path, PathBuilder, Pixmap, Stroke as SkiaStroke, Transform};

use crate::app::geometry::rdp_simplify;

const DOCUMENT_FILE_MAGIC: [u8; 8] = *b"MCANVAS\0";
const DOCUMENT_FORMAT_VERSION: u16 = 2;
const LEGACY_DOCUMENT_FORMAT_VERSION: u16 = 1;

const SPATIAL_CELL_WORLD_SIZE: f32 = 512.0;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TileCoord {
    pub x: i32,
    pub y: i32,
}

pub fn tile_coords_for_bounds(bounds: [f32; 4], world_size: f32) -> Vec<TileCoord> {
    let min_x = (bounds[0] / world_size).floor() as i32;
    let min_y = (bounds[1] / world_size).floor() as i32;
    let max_x = (bounds[2] / world_size).floor() as i32;
    let max_y = (bounds[3] / world_size).floor() as i32;

    let mut coords = Vec::new();
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            coords.push(TileCoord { x, y });
        }
    }
    coords
}

#[derive(Default)]
struct SpatialIndex {
    built: bool,
    stroke_ids_by_cell: HashMap<TileCoord, Vec<usize>>,
    cells_by_stroke: HashMap<usize, Vec<TileCoord>>,
}

// Geometry and its prebuilt tiny-skia path share one stable document slot.
// Empty slots are tombstones: IDs are their indices and are never reused.
pub struct StrokeEntry {
    pub stroke: VectorStroke,
    pub path: Path,
}

// Erased strokes are stored together because one eraser gesture can remove
// many of them. `held == None` means the document owns the stroke; `Some(entry)`
// means this history record owns it.
struct StrokeChange {
    id: usize,
    held: Option<StrokeEntry>,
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
}

pub struct Document {
    // Insertion order is draw order. Tombstones preserve stable IDs and z-order.
    // Slots are not reused or compacted in-memory. Serialization omits tombstones;
    // a future loader can assign compact IDs while rebuilding runtime structures.
    pub entries: Vec<Option<StrokeEntry>>,
    spatial_index: SpatialIndex,
    query_cells: Vec<TileCoord>,
    query_stroke_ids: Vec<usize>,
    undo_stack: Vec<Edit>,
    redo_stack: Vec<Edit>,
    // Eraser movement removes strokes incrementally, but the complete gesture
    // is committed as one history edit when the gesture ends.
    active_erase: Option<Vec<StrokeChange>>,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            spatial_index: SpatialIndex::default(),
            query_cells: Vec::new(),
            query_stroke_ids: Vec::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            active_erase: None,
        }
    }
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

    pub fn ensure_spatial_index_current(&mut self) {
        if self.spatial_index.built {
            return;
        }
        self.spatial_index.stroke_ids_by_cell.clear();
        self.spatial_index.cells_by_stroke.clear();
        for (stroke_id, entry) in self.entries.iter().enumerate() {
            let Some(entry) = entry.as_ref() else {
                continue;
            };
            let cells = tile_coords_for_bounds(entry.stroke.bounds, SPATIAL_CELL_WORLD_SIZE);
            for cell in &cells {
                self.spatial_index
                    .stroke_ids_by_cell
                    .entry(*cell)
                    .or_default()
                    .push(stroke_id);
            }
            self.spatial_index.cells_by_stroke.insert(stroke_id, cells);
        }
        self.spatial_index.built = true;
    }

    // Append a user-created stroke and record it as one undoable edit.
    pub fn append_stroke(&mut self, stroke: VectorStroke, path: Path) -> (usize, [f32; 4]) {
        self.finish_erase();
        let (stroke_id, bounds) = self.append_stroke_untracked(stroke, path);
        self.commit_edit(Edit::StrokeAdded {
            id: stroke_id,
            held: None,
        });
        (stroke_id, bounds)
    }

    // Loading a document must not populate the interactive undo history.
    fn append_stroke_untracked(
        &mut self,
        stroke: VectorStroke,
        path: Path,
    ) -> (usize, [f32; 4]) {
        let bounds = stroke.bounds;
        let stroke_id = self.entries.len();
        self.entries.push(Some(StrokeEntry { stroke, path }));
        self.add_stroke_to_spatial_index(stroke_id, bounds);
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

    pub fn add_stroke_to_spatial_index(&mut self, stroke_id: usize, bounds: [f32; 4]) {
        self.ensure_spatial_index_current();
        if self.spatial_index.cells_by_stroke.contains_key(&stroke_id) {
            return;
        }
        let cells = tile_coords_for_bounds(bounds, SPATIAL_CELL_WORLD_SIZE);
        for cell in &cells {
            self.spatial_index
                .stroke_ids_by_cell
                .entry(*cell)
                .or_default()
                .push(stroke_id);
        }
        self.spatial_index.cells_by_stroke.insert(stroke_id, cells);
    }

    pub fn remove_stroke_from_spatial_index(&mut self, stroke_id: usize) {
        if let Some(cells) = self.spatial_index.cells_by_stroke.remove(&stroke_id) {
            for cell in cells {
                let remove_entry =
                    if let Some(ids) = self.spatial_index.stroke_ids_by_cell.get_mut(&cell) {
                        ids.retain(|id| *id != stroke_id);
                        ids.is_empty()
                    } else {
                        false
                    };
                if remove_entry {
                    self.spatial_index.stroke_ids_by_cell.remove(&cell);
                }
            }
        }
    }

    pub fn stroke_render_data(&self, stroke_id: usize) -> Option<(&VectorStroke, &Path)> {
        let entry = self.entries.get(stroke_id)?.as_ref()?;
        Some((&entry.stroke, &entry.path))
    }

    // The spatial index returns IDs in arbitrary cell order; sorting the stable
    // slot indices restores document/z order without a separate ID->index map.
    pub fn for_each_stroke_render_data_intersecting<F>(&mut self, bounds: [f32; 4], mut visit: F)
    where
        F: FnMut(usize, &VectorStroke, &Path),
    {
        self.ensure_spatial_index_current();
        self.query_cells.clear();
        self.query_cells
            .extend(tile_coords_for_bounds(bounds, SPATIAL_CELL_WORLD_SIZE));
        self.query_stroke_ids.clear();

        for cell in self.query_cells.iter().copied() {
            if let Some(cell_ids) = self.spatial_index.stroke_ids_by_cell.get(&cell) {
                self.query_stroke_ids.extend(cell_ids.iter().copied());
            }
        }
        self.query_stroke_ids.sort_unstable();
        self.query_stroke_ids.dedup();

        for index_in_query in 0..self.query_stroke_ids.len() {
            let stroke_id = self.query_stroke_ids[index_in_query];
            let Some(entry) = self.entries.get(stroke_id).and_then(Option::as_ref) else {
                continue;
            };
            visit(stroke_id, &entry.stroke, &entry.path);
        }
    }

    // Begin one grouped eraser gesture. Individual pointer movements can then
    // add removed strokes to the same edit without creating many undo steps.
    pub fn begin_erase(&mut self) {
        self.finish_erase();
        self.active_erase = Some(Vec::new());
    }

    // Remove the hit strokes while retaining their complete entries in history.
    // The returned bounds let the renderer invalidate only affected tiles.
    pub fn erase_strokes(&mut self, removed_ids: &HashSet<usize>) -> Vec<[f32; 4]> {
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
            self.remove_stroke_from_spatial_index(stroke_id);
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
        debug_assert!(slot.is_none(), "history must not restore over a live stroke");
        *slot = Some(entry);
        self.add_stroke_to_spatial_index(stroke_id, bounds);
    }

    fn take_stroke_entry(&mut self, stroke_id: usize) -> Option<StrokeEntry> {
        let entry = self.entries.get_mut(stroke_id)?.take()?;
        self.remove_stroke_from_spatial_index(stroke_id);
        Some(entry)
    }

    // Toggle an edit between the document and its history record. The callback
    // observes each stroke before ownership moves so the application can
    // calculate screen-space damage without cloning stroke geometry.
    fn toggle_edit<F>(&mut self, edit: &mut Edit, on_change: &mut F)
    where
        F: FnMut(&VectorStroke),
    {
        match edit {
            Edit::StrokeAdded { id, held } => {
                if let Some(entry) = held.take() {
                    on_change(&entry.stroke);
                    self.restore_stroke_entry(*id, *entry);
                } else {
                    let entry = self
                        .take_stroke_entry(*id)
                        .expect("history stroke must be present in its document slot");
                    on_change(&entry.stroke);
                    *held = Some(Box::new(entry));
                }
            }
            Edit::StrokesErased { changes } => {
                for change in changes {
                    if let Some(entry) = change.held.take() {
                        on_change(&entry.stroke);
                        self.restore_stroke_entry(change.id, entry);
                    } else {
                        let entry = self
                            .take_stroke_entry(change.id)
                            .expect("history stroke must be present in its document slot");
                        on_change(&entry.stroke);
                        change.held = Some(entry);
                    }
                }
            }
        }
    }

    pub fn undo<F>(&mut self, mut on_change: F) -> bool
    where
        F: FnMut(&VectorStroke),
    {
        // The application normally calls this only while idle. Refuse to split
        // an in-progress eraser gesture if another caller forgets that rule.
        if self.active_erase.is_some() {
            return false;
        }
        let Some(mut edit) = self.undo_stack.pop() else {
            return false;
        };
        self.toggle_edit(&mut edit, &mut on_change);
        self.redo_stack.push(edit);
        true
    }

    pub fn redo<F>(&mut self, mut on_change: F) -> bool
    where
        F: FnMut(&VectorStroke),
    {
        if self.active_erase.is_some() {
            return false;
        }
        let Some(mut edit) = self.redo_stack.pop() else {
            return false;
        };
        self.toggle_edit(&mut edit, &mut on_change);
        self.undo_stack.push(edit);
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

    // Rebuild all runtime-only structures from persisted vector geometry.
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

        let (strokes, view_center, trailing_bytes) = match header.version {
            LEGACY_DOCUMENT_FORMAT_VERSION => {
                let (strokes, trailing) = postcard::take_from_bytes::<Vec<VectorStroke>>(body)
                    .map_err(|error| format!("invalid document data: {error}"))?;
                (strokes, None, trailing)
            }
            DOCUMENT_FORMAT_VERSION => {
                let (persisted, trailing) =
                    postcard::take_from_bytes::<PersistedDocumentBodyV2>(body)
                        .map_err(|error| format!("invalid document data: {error}"))?;
                if !persisted
                    .view_center
                    .into_iter()
                    .all(|value| value.is_finite())
                {
                    return Err("document contains a non-finite viewport centre".to_owned());
                }
                (persisted.strokes, Some(persisted.view_center), trailing)
            }
            version => {
                return Err(format!(
                    "unsupported MathCanvas document version {} (this build supports {} and {})",
                    version, LEGACY_DOCUMENT_FORMAT_VERSION, DOCUMENT_FORMAT_VERSION
                ));
            }
        };

        if !trailing_bytes.is_empty() {
            return Err("document contains unexpected trailing data".to_owned());
        }

        let mut document = Self::default();
        for (index, stroke) in strokes.into_iter().enumerate() {
            validate_persisted_stroke(&stroke)
                .map_err(|error| format!("invalid stroke {}: {error}", index + 1))?;
            let path = stroke
                .build_render_path()
                .ok_or_else(|| format!("could not rebuild render path for stroke {}", index + 1))?;
            document.append_stroke_untracked(stroke, path);
        }

        Ok((document, view_center))
    }
}

// A borrowed Serde sequence avoids building a second Vec of stroke references
// before serializing. Postcard allocates only the actual output byte buffer.
struct LiveStrokeSequence<'a>(&'a Document);

impl Serialize for LiveStrokeSequence<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let live_count = self
            .0
            .entries
            .iter()
            .filter(|entry| entry.is_some())
            .count();
        let mut sequence = serializer.serialize_seq(Some(live_count))?;
        for entry in self.0.entries.iter().flatten() {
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
struct PersistedDocumentBodyV2 {
    view_center: [f32; 2],
    strokes: Vec<VectorStroke>,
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

    for segment in &stroke.segments {
        if ![
            segment.ctrl1[0],
            segment.ctrl1[1],
            segment.ctrl2[0],
            segment.ctrl2[1],
            segment.end[0],
            segment.end[1],
        ]
        .into_iter()
        .all(|value| value.is_finite())
        {
            return Err("contains non-finite curve coordinates");
        }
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

        let mut segments = Vec::new();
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
        let mut pb = PathBuilder::new();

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
    use std::collections::HashSet;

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
        let removed = document.erase_strokes(&HashSet::from([first, second]));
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
        document.erase_strokes(&HashSet::from([first]));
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
        let (mut loaded, _) = Document::deserialize_from_bytes(&bytes)
            .expect("test document should deserialize");

        assert_eq!(loaded.entries.iter().flatten().count(), 1);
        assert!(!loaded.undo(|_| {}));
    }
}
