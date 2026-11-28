//! Analytic measurements of the connected copper scraps left by a circular opening.
use super::{Regions, TOLERANCE_MM, guard, invalid};
use crate::Result;
use pcbcraft_units::NM_PER_MM;
use solidcore_record::{Seg2, Vec2};

impl Regions {
    /// Measure a discarded component's boundary in nm. Return `None` for a simple
    /// corner cap: two straight supports and one tangent arc from the regrowth disk.
    /// Multiple collinear segments or segments of the same arc do not affect the result.
    pub fn opening_scrap_perimeter_nm(&self, radius_nm: f64) -> Result<Option<f64>> {
        guard("planar opening scrap", || {
            let [region] = self.regions.as_slice() else { return Err(invalid("opening scrap must be one region")) };
            if region.holes.is_empty() && corner_cap(&region.outer.segs, radius_nm / NM_PER_MM as f64) {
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

/// The circular edge of a single-corner cap meets both original sides tangentially.
/// A slot, web or stub has further boundary geometry or crosses at least one side.
fn corner_cap(segs: &[Seg2], radius_mm: f64) -> bool {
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
    if total == 0. || total.abs() >= std::f64::consts::PI {
        return false;
    }
    // Measure tangency against the actual line, not the arc endpoint angle: the
    // Boolean can trim a nearly tangent join without moving the supporting line.
    let Some(after_arc) = ordered.peek().copied().and_then(line_support) else { return false };
    let Some(before_arc) = line_support(&segs[(first + segs.len() - 1) % segs.len()]) else { return false };
    let distance = |(a, n): (Vec2, Vec2), p: Vec2| ((p.x - a.x) * n.x + (p.y - a.y) * n.y).abs();
    if [after_arc, before_arc].into_iter().any(|side| (distance(side, center) - radius).abs() > RESERVE) {
        return false;
    }
    let on = |side, a, b| distance(side, a) <= RESERVE && distance(side, b) <= RESERVE;
    let mut switched = false;
    for edge in ordered {
        let Seg2::Line { a, b } = *edge else { return false };
        if !switched && on(after_arc, a, b) {
            continue;
        }
        if !on(before_arc, a, b) {
            return false;
        }
        switched = true;
    }
    switched
}

/// A point and unit normal defining a nondegenerate supporting line.
fn line_support(seg: &Seg2) -> Option<(Vec2, Vec2)> {
    let Seg2::Line { a, b } = *seg else { return None };
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let length = dx.hypot(dy);
    (length > 0.).then(|| (a, Vec2::new(-dy / length, dx / length)))
}
