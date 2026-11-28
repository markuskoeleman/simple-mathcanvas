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

pub struct Document {
    // Insertion order is draw order. Tombstones preserve stable IDs and z-order.
    // Slots are not reused or compacted in-memory. Serialization omits tombstones;
    // a future loader can assign compact IDs while rebuilding runtime structures.
    pub entries: Vec<Option<StrokeEntry>>,
    last_live_id: Option<usize>,
    spatial_index: SpatialIndex,
    query_cells: Vec<TileCoord>,
    query_stroke_ids: Vec<usize>,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            last_live_id: None,
            spatial_index: SpatialIndex::default(),
            query_cells: Vec::new(),
            query_stroke_ids: Vec::new(),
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

    pub fn append_stroke(&mut self, stroke: VectorStroke, path: Path) -> (usize, [f32; 4]) {
        let bounds = stroke.bounds;
        let stroke_id = self.entries.len();
        self.entries.push(Some(StrokeEntry { stroke, path }));
        self.last_live_id = Some(stroke_id);
        self.add_stroke_to_spatial_index(stroke_id, bounds);
        (stroke_id, bounds)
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

    // Undo removes the newest live stroke. `last_live_id` avoids repeatedly
    // scanning a long tail of tombstones while preserving stable slot IDs.
    pub fn pop_last_stroke(&mut self) -> Option<VectorStroke> {
        let stroke_id = self.last_live_id?;
        let entry = self.entries.get_mut(stroke_id)?.take()?;
        self.remove_stroke_from_spatial_index(stroke_id);
        self.last_live_id = self.entries[..stroke_id].iter().rposition(Option::is_some);
        Some(entry.stroke)
    }

    // Erasure takes only the hit entries. No document-wide vector compaction or
    // hash-map rebuild occurs; removed geometry and paths are dropped immediately.
    pub fn remove_strokes(&mut self, removed_ids: &HashSet<usize>) -> Vec<VectorStroke> {
        if removed_ids.is_empty() {
            return Vec::new();
        }

        let previous_last_live_id = self.last_live_id;
        let removed_last_live =
            previous_last_live_id.is_some_and(|stroke_id| removed_ids.contains(&stroke_id));

        let mut removed = Vec::with_capacity(removed_ids.len());
        for &stroke_id in removed_ids {
            let Some(entry) = self.entries.get_mut(stroke_id).and_then(Option::take) else {
                continue;
            };
            self.remove_stroke_from_spatial_index(stroke_id);
            removed.push(entry.stroke);
            // `entry.path` is intentionally dropped with the removed entry.
        }

        if removed_last_live {
            if let Some(last_id) = previous_last_live_id {
                self.last_live_id = self.entries[..last_id].iter().rposition(Option::is_some);
            } else {
                self.last_live_id = None;
            }
        }
        removed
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
            document.append_stroke(stroke, path);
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
