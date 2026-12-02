//! Bounded, chorded teardrop for an axis-aligned stem ending inside a perpendicular host track.
use super::{Error, Parameters};
use crate::{board::track::Track, schematic::Point};

/// The two quadratic shoulders each have eight chords. The first cell sits inside the host.
const STEPS: i64 = 8;

/// Exact represented copper, with one outer boundary for distance/export and a convex
/// partition for containment and penetration. Cells meet only at their shared seams.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::board) struct Taper {
    start: Point,
    boundary: Vec<Point>,
    cells: Vec<[Point; 4]>,
}

impl Taper {
    /// First boundary vertex; derivation refuses an empty boundary.
    pub(in crate::board) fn start(&self) -> Point {
        self.start
    }

    /// Clockwise copper boundary, including straight shoulders inside the host.
    pub(in crate::board) fn boundary(&self) -> &[Point] {
        &self.boundary
    }

    /// Convex cells in stem order, each with its forward cross-section at indices 1 and 2.
    pub(in crate::board) fn cells(&self) -> &[[Point; 4]] {
        &self.cells
    }

    /// Open-cell clipping omits segments that run on a seam. A positive overlap with
    /// an internal seam still enters the polygon's open interior, except at its tips.
    pub(in crate::board) fn segment_follows_interior_seam(&self, a: Point, b: Point) -> bool {
        self.cells.iter().take(self.cells.len().saturating_sub(1)).any(|cell| {
            let [_, lo, hi, _] = *cell;
            let (values, ends) = if lo.x_nm == hi.x_nm && a.x_nm == lo.x_nm && b.x_nm == lo.x_nm {
                ([a.y_nm, b.y_nm], [lo.y_nm, hi.y_nm])
            } else if lo.y_nm == hi.y_nm && a.y_nm == lo.y_nm && b.y_nm == lo.y_nm {
                ([a.x_nm, b.x_nm], [lo.x_nm, hi.x_nm])
            } else {
                return false;
            };
            values[0].max(values[1]).min(ends[0].max(ends[1])) > values[0].min(values[1]).max(ends[0].min(ends[1]))
        })
    }
}

/// Return the varying coordinate, both ends in that coordinate, and the fixed coordinate.
fn axis(track: &Track) -> Option<(bool, i64, i64, i64)> {
    let (a, b) = (track.start, track.end);
    match (a.x_nm == b.x_nm, a.y_nm == b.y_nm) {
        (false, true) => Some((true, a.x_nm, b.x_nm, a.y_nm)),
        (true, false) => Some((false, a.y_nm, b.y_nm, a.x_nm)),
        _ => None,
    }
}

/// Return `true` when `stem` is an axis-aligned track ending strictly inside perpendicular
/// same-layer `host`, matching the T-junction geometry accepted by [`derive`].
pub(super) fn is_junction(stem: &Track, host: &Track) -> bool {
    let (Some((along_x, a, b, cross)), Some((host_along_x, l, r, root))) = (axis(stem), axis(host)) else {
        return false;
    };
    stem.id != host.id
        && stem.layer == host.layer
        && along_x != host_along_x
        && cross > l.min(r)
        && cross < l.max(r)
        && (a == root || b == root)
}

/// Grow a taper from the center of the host. The sampled quadratic starts tangent to the host
/// edge and finishes tangent to the stem. Only whole-nm cells are represented; a collapsed
/// station, an insufficient flare or an overlong request is refused, never exported.
pub(super) fn derive(stem: &Track, host: &Track, parameters: Parameters) -> Result<Taper, Error> {
    let (Some((along_x, a, b, cross)), Some((host_along_x, l, r, root))) = (axis(stem), axis(host)) else {
        return Err(Error::NotJunction);
    };
    if stem.layer != host.layer || along_x == host_along_x || cross <= l.min(r) || cross >= l.max(r) {
        return Err(Error::NotJunction);
    }
    let far = if a == root {
        b
    } else if b == root {
        a
    } else {
        return Err(Error::NotJunction);
    };
    let sign = (far - root).signum();
    let (extension, width_cap) = parameters.for_diameter(host.width_nm);
    let shoulder = host.width_nm / 2;
    if shoulder + extension > (far - root).abs() {
        return Err(Error::TrackTooShort);
    }
    // Leave both shoulders on the straight portion of the host (never over its end caps).
    let wide = (width_cap / 2).min((cross - l).abs()).min((cross - r).abs());
    let narrow = stem.width_nm / 2;
    let flare = wide - narrow;
    if flare < STEPS {
        return Err(Error::WidthLimit);
    }
    let at = |distance: i64, offset: i64| {
        let axial = root + sign * distance;
        let side = cross + sign * offset;
        if along_x { Point { x_nm: axial, y_nm: side } } else { Point { x_nm: side, y_nm: axial } }
    };
    let section = |distance: i64, half: i64| {
        if along_x { [at(distance, -half), at(distance, half)] } else { [at(distance, half), at(distance, -half)] }
    };
    let mut sections = vec![section(0, wide)];
    let mut last = 0;
    for step in 0..=STEPS {
        let distance = shoulder + extension * step.pow(2) / STEPS.pow(2);
        if distance <= last {
            return Err(Error::UnrepresentableContour);
        }
        let half = narrow + flare * (STEPS - step).pow(2) / STEPS.pow(2);
        sections.push(section(distance, half));
        last = distance;
    }
    let boundary: Vec<_> = sections.iter().map(|s| s[0]).chain(sections.iter().rev().map(|s| s[1])).collect();
    let Some(&start) = boundary.first() else {
        return Err(Error::UnrepresentableContour);
    };
    if !boundary.iter().all(crate::wire::valid_point) {
        return Err(Error::UnrepresentableContour);
    }
    let cells = sections.iter().zip(sections.iter().skip(1)).map(|(near, far)| [near[0], far[0], far[1], near[1]]).collect();
    Ok(Taper { start, boundary, cells })
}
