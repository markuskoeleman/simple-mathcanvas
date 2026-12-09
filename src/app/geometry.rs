use crate::app::document::VectorStroke;

// Controls the density and smoothness of captured handwriting.
// Sampling distance is measured in screen pixels, keeping input
// consistent at the fixed writing scale. The simplification ratio determines
// how aggressively redundant points are removed when a stroke is
// committed. Its tolerance is also converted to world space using
// the current zoom level.
pub const STROKE_SAMPLE_DISTANCE_PX: f32 = 2.0;
pub const STROKE_SIMPLIFICATION_RATIO: f32 = 0.5;

pub const ERASER_FLATNESS_PX: f32 = 0.75;
const ERASER_MAX_SUBDIVISION_DEPTH: u32 = 12;

pub fn rdp_simplify(pts: &[[f32; 2]], epsilon: f32) -> Vec<[f32; 2]> {
    if pts.len() < 3 {
        return pts.to_vec();
    }

    // Iterative Douglas-Peucker avoids recursive calls and the temporary Vec
    // allocations made at every level of the recursive implementation.
    // Keep the same distance calculation and strict comparisons as the
    // original implementation so points near the tolerance boundary behave
    // consistently.
    let mut keep = vec![false; pts.len()];
    keep[0] = true;
    keep[pts.len() - 1] = true;

    let mut stack = Vec::new();
    stack.push((0usize, pts.len() - 1));

    while let Some((start_index, end_index)) = stack.pop() {
        if end_index <= start_index + 1 {
            continue;
        }

        let first = pts[start_index];
        let last = pts[end_index];
        let dx = last[0] - first[0];
        let dy = last[1] - first[1];
        let len_sq = dx * dx + dy * dy;

        let mut max_dist = 0.0f32;
        let mut max_dist_sq = 0.0f32;
        let mut furthest_index = start_index;

        for (index, point) in pts.iter().enumerate().take(end_index).skip(start_index + 1) {
            let dist_sq = if len_sq < 1e-6 {
                (point[0] - first[0]).powi(2) + (point[1] - first[1]).powi(2)
            } else {
                let t = (((point[0] - first[0]) * dx + (point[1] - first[1]) * dy) / len_sq)
                    .clamp(0.0, 1.0);
                let proj_x = first[0] + t * dx;
                let proj_y = first[1] + t * dy;
                (point[0] - proj_x).powi(2) + (point[1] - proj_y).powi(2)
            };

            if dist_sq > max_dist_sq {
                max_dist_sq = dist_sq;
                // Retain the original rounded-distance tie break.
                let dist = dist_sq.sqrt();
                if dist > max_dist {
                    max_dist = dist;
                    furthest_index = index;
                }
            }
        }

        if max_dist > epsilon {
            keep[furthest_index] = true;
            // Push right first so the left interval is processed next, matching
            // the original recursive traversal order (the retained set is the
            // same either way).
            stack.push((furthest_index, end_index));
            stack.push((start_index, furthest_index));
        }
    }

    pts.iter()
        .zip(keep.iter())
        .filter_map(|(point, &retained)| retained.then_some(*point))
        .collect()
}

fn point_to_segment_distance_squared(point: [f32; 2], start: [f32; 2], end: [f32; 2]) -> f32 {
    let dx = end[0] - start[0];
    let dy = end[1] - start[1];

    let len_sq = dx * dx + dy * dy;

    let t = if len_sq > 1e-6 {
        (((point[0] - start[0]) * dx + (point[1] - start[1]) * dy) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let closest_x = start[0] + t * dx;
    let closest_y = start[1] + t * dy;

    let diff_x = point[0] - closest_x;
    let diff_y = point[1] - closest_y;

    diff_x * diff_x + diff_y * diff_y
}

fn midpoint(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5]
}

fn orientation(a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> f32 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn segments_intersect(a: [f32; 2], b: [f32; 2], c: [f32; 2], d: [f32; 2]) -> bool {
    const EPSILON: f32 = 1e-6;

    let o1 = orientation(a, b, c);
    let o2 = orientation(a, b, d);
    let o3 = orientation(c, d, a);
    let o4 = orientation(c, d, b);

    let proper_intersection = ((o1 > EPSILON && o2 < -EPSILON) || (o1 < -EPSILON && o2 > EPSILON))
        && ((o3 > EPSILON && o4 < -EPSILON) || (o3 < -EPSILON && o4 > EPSILON));

    if proper_intersection {
        return true;
    }

    fn on_segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> bool {
        p[0] >= a[0].min(b[0]) - 1e-6
            && p[0] <= a[0].max(b[0]) + 1e-6
            && p[1] >= a[1].min(b[1]) - 1e-6
            && p[1] <= a[1].max(b[1]) + 1e-6
    }

    (o1.abs() <= EPSILON && on_segment(c, a, b))
        || (o2.abs() <= EPSILON && on_segment(d, a, b))
        || (o3.abs() <= EPSILON && on_segment(a, c, d))
        || (o4.abs() <= EPSILON && on_segment(b, c, d))
}

fn segment_to_segment_distance_squared(a: [f32; 2], b: [f32; 2], c: [f32; 2], d: [f32; 2]) -> f32 {
    if segments_intersect(a, b, c, d) {
        return 0.0;
    }

    point_to_segment_distance_squared(a, c, d)
        .min(point_to_segment_distance_squared(b, c, d))
        .min(point_to_segment_distance_squared(c, a, b))
        .min(point_to_segment_distance_squared(d, a, b))
}

fn cubic_touched_by_eraser(
    p0: [f32; 2],
    p1: [f32; 2],
    p2: [f32; 2],
    p3: [f32; 2],
    eraser_from: [f32; 2],
    eraser_to: [f32; 2],
    hit_radius: f32,
    capsule_bounds: [f32; 4],
    flatness_tolerance: f32,
    depth: u32,
) -> bool {
    // A cubic Bézier curve lies inside the convex hull of its control points.
    // If that control-point AABB misses the swept eraser capsule's AABB, this
    // entire curve segment can be rejected before flatness/subdivision work.
    let min_x = p0[0].min(p1[0]).min(p2[0]).min(p3[0]);
    let min_y = p0[1].min(p1[1]).min(p2[1]).min(p3[1]);
    let max_x = p0[0].max(p1[0]).max(p2[0]).max(p3[0]);
    let max_y = p0[1].max(p1[1]).max(p2[1]).max(p3[1]);
    if max_x < capsule_bounds[0]
        || min_x > capsule_bounds[2]
        || max_y < capsule_bounds[1]
        || min_y > capsule_bounds[3]
    {
        return false;
    }

    // Measure how far the control points deviate from
    // the straight line connecting the curve's endpoints.
    let deviation_sq = point_to_segment_distance_squared(p1, p0, p3)
        .max(point_to_segment_distance_squared(p2, p0, p3));

    let deviation = deviation_sq.sqrt();

    // If sufficiently flat, approximate the curve with one line.
    if deviation <= flatness_tolerance || depth >= ERASER_MAX_SUBDIVISION_DEPTH {
        // Expand the hit radius by the approximation error.
        // This avoids missing intersections due to flattening.
        let allowed_radius = hit_radius + deviation;

        return segment_to_segment_distance_squared(p0, p3, eraser_from, eraser_to)
            <= allowed_radius * allowed_radius;
    }

    // Subdivide using De Casteljau's algorithm.
    let p01 = midpoint(p0, p1);
    let p12 = midpoint(p1, p2);
    let p23 = midpoint(p2, p3);

    let p012 = midpoint(p01, p12);
    let p123 = midpoint(p12, p23);

    let middle = midpoint(p012, p123);

    // Check the first half. Stop immediately if it intersects.
    if cubic_touched_by_eraser(
        p0,
        p01,
        p012,
        middle,
        eraser_from,
        eraser_to,
        hit_radius,
        capsule_bounds,
        flatness_tolerance,
        depth + 1,
    ) {
        return true;
    }

    // Otherwise check the second half.
    cubic_touched_by_eraser(
        middle,
        p123,
        p23,
        p3,
        eraser_from,
        eraser_to,
        hit_radius,
        capsule_bounds,
        flatness_tolerance,
        depth + 1,
    )
}

pub fn stroke_touched_by_eraser(
    stroke: &VectorStroke,
    from: [f32; 2],
    to: [f32; 2],
    eraser_radius: f32,
    flatness_tolerance: f32,
) -> bool {
    let hit_radius = eraser_radius + stroke.width * 0.5;

    // Broad-phase stroke rejection. The stored stroke bounds include brush
    // padding; the capsule uses the eraser's centreline radius here.
    let min_x = from[0].min(to[0]) - eraser_radius;
    let min_y = from[1].min(to[1]) - eraser_radius;
    let max_x = from[0].max(to[0]) + eraser_radius;
    let max_y = from[1].max(to[1]) + eraser_radius;

    if stroke.bounds[2] < min_x
        || stroke.bounds[0] > max_x
        || stroke.bounds[3] < min_y
        || stroke.bounds[1] > max_y
    {
        return false;
    }

    // Inflate by the complete hit radius, including half the stroke width.
    // This is computed once per stroke/eraser query and reused for every cubic.
    let capsule_bounds = [
        from[0].min(to[0]) - hit_radius,
        from[1].min(to[1]) - hit_radius,
        from[0].max(to[0]) + hit_radius,
        from[1].max(to[1]) + hit_radius,
    ];

    let mut curve_start = stroke.start;

    for segment in &stroke.segments {
        if cubic_touched_by_eraser(
            curve_start,
            segment.ctrl1,
            segment.ctrl2,
            segment.end,
            from,
            to,
            hit_radius,
            capsule_bounds,
            flatness_tolerance,
            0,
        ) {
            return true;
        }

        curve_start = segment.end;
    }

    false
}
