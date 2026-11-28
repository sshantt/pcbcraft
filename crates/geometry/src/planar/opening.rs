//! Analytic measurements of the connected copper scraps left by a circular opening.
use super::{Regions, TOLERANCE_MM, guard, invalid};
use crate::Result;
use pcbcraft_units::NM_PER_MM;
use solidcore_record::{Seg2, Vec2};

impl Regions {
    /// Measure a discarded component's boundary in nm. Return `None` for a simple
    /// corner cap: a convex chain of straight supports and one tangent regrowth arc.
    /// The untrimmed angle between the outer supports must meet `min_corner_deg`,
    /// so a bevel cannot disguise an acute wedge as an ordinary corner.
    pub fn opening_scrap_perimeter_nm(&self, radius_nm: f64, min_corner_deg: f64) -> Result<Option<f64>> {
        if !(0. ..=180.).contains(&min_corner_deg) {
            return Err(invalid("the corner angle limit must be 0–180 degrees"));
        }
        guard("planar opening scrap", || {
            let [region] = self.regions.as_slice() else { return Err(invalid("opening scrap must be one region")) };
            if region.holes.is_empty() && corner_cap(&region.outer.segs, radius_nm / NM_PER_MM as f64, min_corner_deg.to_radians()) {
                return Ok(None);
            }
            let mut length = 0.;
            for seg in region.loops().flat_map(|lp| &lp.segs) {
                length += match *seg {
                    Seg2::Line { a, b } => (b.x - a.x).hypot(b.y - a.y),
                    Seg2::Arc { radius, sweep, .. } => radius * sweep.abs(),
                    _ => return Err(invalid("unsupported curve in opening scrap")),
                };
            }
            Ok(Some(length * NM_PER_MM as f64))
        })
    }
}

/// A corner cap closes against a single regrowth arc, tangent to both outer supports.
/// Convex bevels can trim the wedge between those supports without cutting into the disk.
/// Exempt only a broad corner: a flat tip can hide a narrow angle between the flanks.
fn corner_cap(segs: &[Seg2], radius_mm: f64, min_corner_rad: f64) -> bool {
    use std::f64::consts::PI;

    const RESERVE: f64 = 2. * TOLERANCE_MM;
    let Some(first) = segs
        .iter()
        .enumerate()
        .position(|(i, seg)| matches!(seg, Seg2::Arc { .. }) && matches!(segs[(i + segs.len() - 1) % segs.len()], Seg2::Line { .. }))
    else {
        return false;
    };
    let Seg2::Arc { center, radius, sweep, .. } = segs[first] else { return false };
    if (radius - radius_mm).abs() > RESERVE {
        return false;
    }
    let mut ordered = segs[first + 1..].iter().chain(&segs[..first]).peekable();
    let mut total = sweep;
    while let Some(Seg2::Arc { center: other, radius: size, sweep: part, .. }) = ordered.peek().copied() {
        if (other.x - center.x).hypot(other.y - center.y) > RESERVE || (*size - radius).abs() > RESERVE || part.signum() != sweep.signum() {
            return false;
        }
        total += part;
        let _ = ordered.next();
    }
    if total == 0. || total.abs() >= PI {
        return false;
    }
    // Measure tangency against the actual line, not the arc endpoint angle: the
    // Boolean can trim a nearly tangent join without moving the supporting line.
    let Some(after_arc) = ordered.peek().copied().and_then(line_support) else { return false };
    let Some(before_arc) = line_support(&segs[(first + segs.len() - 1) % segs.len()]) else { return false };
    // The arc bends away from the scrap. Its sign gives the interior side of
    // the original chain independent of winding (left for a clockwise arc).
    let inward = -total.signum();
    let clearance = |(a, n): (Vec2, Vec2)| inward * ((center.x - a.x) * n.x + (center.y - a.y) * n.y);
    if [after_arc, before_arc].into_iter().any(|side| (clearance(side) - radius).abs() > RESERVE) {
        return false;
    }
    // A bevel may be farther from the disk than the tangent sides. Every
    // support must still contain the disk on its material side, and the chain
    // must turn only convexly.
    const TURN_EPS: f64 = 1e-12;
    let mut previous = after_arc.1;
    let mut turning = 0.;
    for edge in ordered {
        let Some(side) = line_support(edge) else { return false };
        let normal = side.1;
        let cross = previous.x * normal.y - previous.y * normal.x;
        let dot = previous.x * normal.x + previous.y * normal.y;
        let turn = (inward * cross).atan2(dot);
        if turn < -TURN_EPS || clearance(side) + RESERVE < radius {
            return false;
        }
        turning += turn.max(0.);
        previous = normal;
    }
    // The convex turns telescope to the exterior turn between the two tangent
    // supports. Use those lines rather than the possibly trimmed arc sweep.
    (TURN_EPS..PI).contains(&turning) && PI - turning + TURN_EPS >= min_corner_rad
}

/// A point and unit normal defining a nondegenerate supporting line.
fn line_support(seg: &Seg2) -> Option<(Vec2, Vec2)> {
    let Seg2::Line { a, b } = *seg else { return None };
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let length = dx.hypot(dy);
    (length > 0.).then(|| (a, Vec2::new(-dy / length, dx / length)))
}
