//! Analytic measurements of the connected copper scraps left by a circular opening.
use super::{Regions, TOLERANCE_MM, guard, invalid};
use crate::Result;
use pcbcraft_units::NM_PER_MM;
use solidcore_record::{Seg2, Vec2};

impl Regions {
    /// Measure a discarded component's boundary in nm. Return `None` for a simple
    /// corner cap: one tangent regrowth arc against straight or void-side circular
    /// supports. The sum of the convex vertex turns must leave an angle of at least
    /// `min_corner_deg`, so a bevel or curved clearance cannot disguise an acute wedge.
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

const RESERVE: f64 = 2. * TOLERANCE_MM;

/// A corner cap closes against one regrowth arc, possibly split by the Boolean.
/// Try every same-circle run of the opening radius: a clearance arc can have
/// that radius too. Ignore where the cyclic contour happens to start.
fn corner_cap(segs: &[Seg2], radius_mm: f64, min_corner_rad: f64) -> bool {
    segs.iter().enumerate().any(|(first, seg)| {
        let Seg2::Arc { center, radius, sweep, .. } = *seg else { return false };
        if (radius - radius_mm).abs() > RESERVE || sweep == 0. {
            return false;
        }
        let part = |seg: &Seg2| match *seg {
            Seg2::Arc { center: other, radius: size, sweep: angle, .. }
                if (other.x - center.x).hypot(other.y - center.y) <= RESERVE
                    && (size - radius).abs() <= RESERVE
                    && (size - radius_mm).abs() <= RESERVE
                    && angle != 0.
                    && angle.signum() == sweep.signum() =>
            {
                Some(angle)
            }
            _ => None,
        };
        if part(&segs[(first + segs.len() - 1) % segs.len()]).is_some() {
            return false;
        }
        let mut chain = segs[first + 1..].iter().chain(&segs[..first]).peekable();
        let mut total = sweep;
        while let Some(angle) = chain.peek().and_then(|seg| part(seg)) {
            total += angle;
            let _ = chain.next();
        }
        cap_supports(chain, center, radius, total, min_corner_rad)
    })
}

#[derive(Clone, Copy)]
struct Support {
    start: Vec2,
    end: Vec2,
    clearance: f64,
}

/// Verify tangency at the ends, disk clearance along the chain and a non-acute convex turn.
fn cap_supports<'a>(chain: impl Iterator<Item = &'a Seg2>, center: Vec2, radius: f64, sweep: f64, min_corner_rad: f64) -> bool {
    use std::f64::consts::PI;

    if sweep.abs() >= PI {
        return false;
    }
    // The regrowth arc bends away from the scrap; its sign defines the
    // material side of the support chain, independent of winding.
    let inward = -sweep.signum();
    let mut supports = chain.map(|seg| support(seg, center, inward));
    let Some(Some(first)) = supports.next() else { return false };
    let tangent = |side: Support| (side.clearance - radius).abs() <= RESERVE;
    if !tangent(first) {
        return false;
    }
    const TURN_EPS: f64 = 1e-12;
    let mut previous = first;
    let mut turning = 0.;
    for side in supports {
        let Some(side) = side else { return false };
        let (a, b) = (previous.end, side.start);
        let cross = a.x * b.y - a.y * b.x;
        let dot = a.x * b.x + a.y * b.y;
        let turn = (inward * cross).atan2(dot);
        if (dot < 0. && cross.abs() <= TURN_EPS) || turn < -TURN_EPS || side.clearance + RESERVE < radius {
            return false;
        }
        turning += turn.max(0.);
        previous = side;
    }
    // Count convex vertex turns, not the intervening arcs' curvature away
    // from copper. The regrowth sweep alone would understate a curved tip.
    tangent(previous) && (TURN_EPS..PI).contains(&turning) && PI - turning + TURN_EPS >= min_corner_rad
}

/// Return endpoint tangents and signed distance to a line or exterior of a void circle.
fn support(seg: &Seg2, disk: Vec2, inward: f64) -> Option<Support> {
    match *seg {
        Seg2::Line { a, b } => {
            let (dx, dy) = (b.x - a.x, b.y - a.y);
            let len = dx.hypot(dy);
            if len == 0. {
                return None;
            }
            let tangent = Vec2::new(dx / len, dy / len);
            let clearance = inward * (-(disk.x - a.x) * tangent.y + (disk.y - a.y) * tangent.x);
            Some(Support { start: tangent, end: tangent, clearance })
        }
        // Only void-side arcs qualify, and the disk must lie outside their
        // support circles. A convex copper arc could be a rounded stub.
        Seg2::Arc { center, radius, start, sweep } if radius > 0. && sweep != 0. && sweep.signum() == -inward => {
            let tangent = |angle: f64| Vec2::new(inward * angle.sin(), -inward * angle.cos());
            let clearance = (disk.x - center.x).hypot(disk.y - center.y) - radius;
            Some(Support { start: tangent(start), end: tangent(start + sweep), clearance })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::{FRAC_PI_2, PI};

    /// A competing same-radius void arc and a split across the seam cannot hide the true cap.
    #[test]
    fn corner_cap_finds_split_regrowth_when_void_arcs_have_the_same_radius() {
        let radius: f64 = 0.075;
        let half_pitch = radius * 0.8;
        let tip_y = (radius.powi(2) - half_pitch.powi(2)).sqrt();
        let disk_y = ((2. * radius).powi(2) - half_pitch.powi(2)).sqrt();
        let tip_angle = tip_y.atan2(half_pitch);
        let tangent_angle = disk_y.atan2(half_pitch);
        let arc = |x, y, start, end| Seg2::Arc { center: Vec2::new(x, y), radius, start, sweep: end - start };
        let mut segs = [
            arc(-half_pitch, 0., tangent_angle, tip_angle),
            arc(half_pitch, 0., PI - tip_angle, PI - tangent_angle),
            arc(0., disk_y, -tangent_angle, -FRAC_PI_2),
            arc(0., disk_y, -FRAC_PI_2, tangent_angle - PI),
        ];
        let min = 30_f64.to_radians();
        for _ in 0..segs.len() {
            assert!(corner_cap(&segs, radius, min));
            assert!(!corner_cap(&segs, radius, 80_f64.to_radians()));
            segs.rotate_left(1);
        }
    }
}
