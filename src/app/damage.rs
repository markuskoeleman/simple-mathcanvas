use std::num::NonZeroU32;

use softbuffer::Rect;

// Keep disjoint damage regions separate, but bound history and per-frame work.
const MAX_DAMAGE_RECTS: usize = 24;

// A rectangle describing the portion of the framebuffer that changed.
// Coordinates use exclusive maximum bounds: x1 and y1 are not included.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PixelRect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

impl PixelRect {
    pub fn full(width: u32, height: u32) -> Self {
        Self {
            x0: 0,
            y0: 0,
            x1: width,
            y1: height,
        }
    }

    pub fn from_bounds(
        min_x: f32,
        min_y: f32,
        max_x: f32,
        max_y: f32,
        padding: f32,
        width: u32,
        height: u32,
    ) -> Option<Self> {
        let x0 = (min_x - padding).floor().clamp(0.0, width as f32) as u32;
        let y0 = (min_y - padding).floor().clamp(0.0, height as f32) as u32;
        let x1 = (max_x + padding).ceil().clamp(0.0, width as f32) as u32;
        let y1 = (max_y + padding).ceil().clamp(0.0, height as f32) as u32;

        if x0 >= x1 || y0 >= y1 {
            return None;
        }

        Some(Self { x0, y0, x1, y1 })
    }

    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    fn area(self) -> u64 {
        (self.x1 - self.x0) as u64 * (self.y1 - self.y0) as u64
    }

    pub fn to_softbuffer_rect(self) -> Rect {
        Rect {
            x: self.x0,
            y: self.y0,
            width: NonZeroU32::new(self.x1 - self.x0).unwrap(),
            height: NonZeroU32::new(self.y1 - self.y0).unwrap(),
        }
    }
}

// Insert one damaged rectangle while preserving spatial locality. Strongly
// overlapping rectangles are coalesced; distant rectangles remain independent.
// If the list reaches its fixed bound, merge the pair with the least extra area.
pub fn add_damage_rect(rects: &mut Vec<PixelRect>, mut rect: PixelRect) {
    let mut index = 0;
    while index < rects.len() {
        let existing = rects[index];
        let union = existing.union(rect);
        let largest_area = existing.area().max(rect.area());

        // Merge duplicates/containment and close overlaps, but do not let a
        // growing diagonal bounding box absorb every later segment.
        if union.area() <= largest_area.saturating_add(largest_area / 4) {
            rect = union;
            rects.swap_remove(index);
            index = 0;
        } else {
            index += 1;
        }
    }
    rects.push(rect);

    while rects.len() > MAX_DAMAGE_RECTS {
        let mut best_pair = (0usize, 1usize);
        let mut best_extra_area = u64::MAX;

        for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                let a = rects[i];
                let b = rects[j];
                let extra_area = a
                    .union(b)
                    .area()
                    .saturating_sub(a.area().saturating_add(b.area()));
                if extra_area < best_extra_area {
                    best_extra_area = extra_area;
                    best_pair = (i, j);
                }
            }
        }

        let (i, j) = best_pair;
        let merged = rects[i].union(rects[j]);
        rects.swap_remove(j);
        rects.swap_remove(i);

        // The merged rectangle may now overlap another nearby region.
        let mut merged = merged;
        let mut index = 0;
        while index < rects.len() {
            let existing = rects[index];
            let union = existing.union(merged);
            let largest_area = existing.area().max(merged.area());
            if union.area() <= largest_area.saturating_add(largest_area / 4) {
                merged = union;
                rects.swap_remove(index);
                index = 0;
            } else {
                index += 1;
            }
        }
        rects.push(merged);
    }
}

// Coalesce rectangles emitted along a stroke before inserting them into the
// bounded damage set. Neighbouring segments are usually spatially adjacent,
// so this keeps the expensive bounded-set merge work proportional to the
// number of spatial runs rather than the number of raw stroke samples.
pub fn coalesce_ordered<I>(rects: I, out: &mut Vec<PixelRect>)
where
    I: IntoIterator<Item = PixelRect>,
{
    let mut run: Option<PixelRect> = None;

    for rect in rects {
        run = Some(match run {
            None => rect,
            Some(current) => {
                let union = current.union(rect);
                let separate_area = current.area().saturating_add(rect.area());
                let merge_limit = separate_area.saturating_add(separate_area / 2);

                if union.area() <= merge_limit {
                    union
                } else {
                    add_damage_rect(out, current);
                    rect
                }
            }
        });
    }

    if let Some(rect) = run {
        add_damage_rect(out, rect);
    }
}
