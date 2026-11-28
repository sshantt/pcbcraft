//! Analytic measurements of the connected copper scraps left by a circular opening.
use super::{Regions, TOLERANCE_MM, guard, invalid};
use crate::Result;
use pcbcraft_units::NM_PER_MM;
use solidcore_record::{Seg2, Vec2};

impl Regions {
    /// Measure a discarded component's boundary in nm. Return `None` for a simple
    /// corner cap: one tangent regrowth arc against straight or void-side circular
    /// supports. Tangent joins between supports do not count as convex turns.
    /// The sum of the convex vertex turns must leave an angle of at least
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

#[derive(Clone, Copy)]
struct OpeningArc {
    center: Vec2,
    radius: f64,
    sweep: f64,
}

impl OpeningArc {
    fn from_segment(seg: &Seg2, opening_radius: f64) -> Option<Self> {
        match *seg {
            Seg2::Arc { center, radius, sweep, .. } if (radius - opening_radius).abs() <= RESERVE && sweep != 0. => {
                Some(Self { center, radius, sweep })
            }
            _ => None,
        }
    }

    fn same_circle(self, other: Self) -> bool {
        (self.center.x - other.center.x).hypot(self.center.y - other.center.y) <= RESERVE
            && (self.radius - other.radius).abs() <= RESERVE
            && self.sweep.signum() == other.sweep.signum()
    }

    fn tangent_to(self, seg: &Seg2) -> bool {
        support(seg, self.center, -self.sweep.signum()).is_some_and(|side| (side.clearance - self.radius).abs() <= RESERVE)
    }
}

/// Find a single opening-radius run tangent to its two bounding supports. A
/// clearance arc can have the same radius, so radius alone cannot identify it.
/// A web can close against two different opening disks. Scan the cyclic runs
/// once, then check the remaining support chain only for an unambiguous disk.
fn corner_cap(segs: &[Seg2], radius_mm: f64, min_corner_rad: f64) -> bool {
    let len = segs.len();
    if len < 3 {
        return false;
    }
    let arc_at = |i: usize| OpeningArc::from_segment(&segs[i % len], radius_mm);
    let Some(seam) = (0..len).find(|&i| !arc_at(i).zip(arc_at(i + len - 1)).is_some_and(|(arc, previous)| arc.same_circle(previous))) else {
        return false;
    };
    let end = seam + len;
    let mut i = seam;
    let mut candidate = None;
    while i < end {
        let start = i;
        i += 1;
        let Some(mut arc) = arc_at(start) else { continue };
        while i < end {
            let Some(part) = arc_at(i).filter(|&part| arc.same_circle(part)) else { break };
            arc.sweep += part.sweep;
            i += 1;
        }
        if arc.tangent_to(&segs[(start + len - 1) % len]) && arc.tangent_to(&segs[i % len]) {
            if candidate.is_some() {
                return false;
            }
            candidate = Some((i, start + len, arc));
        }
    }
    candidate.is_some_and(|(after, before, arc)| {
        cap_supports((after..before).map(|index| &segs[index % len]), arc.center, arc.radius, arc.sweep, min_corner_rad)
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
    let mut supports = chain.map(|seg| support(seg, center, inward).map(|side| (seg, side)));
    let Some(Some((mut previous_seg, mut previous))) = supports.next() else { return false };
    let mut turning = 0.;
    for side in supports {
        let Some((seg, side)) = side else { return false };
        if side.clearance + RESERVE < radius {
            return false;
        }
        let Some(turn) = support_turn(previous_seg, previous.end, seg, side.start, inward) else { return false };
        turning += turn;
        (previous_seg, previous) = (seg, side);
    }
    // Count convex vertex turns, not the intervening arcs' curvature away
    // from copper. The regrowth sweep alone would understate a curved tip.
    (TURN_EPS..PI).contains(&turning) && PI - turning + TURN_EPS >= min_corner_rad
}

const TURN_EPS: f64 = 1e-12;

fn support_turn(previous: &Seg2, a: Vec2, next: &Seg2, b: Vec2, inward: f64) -> Option<f64> {
    let cross = a.x * b.y - a.y * b.x;
    let dot = a.x * b.x + a.y * b.y;
    // A Boolean endpoint on tangent carriers may give a small apparent turn
    // of either sign. The carriers distinguish a smooth join or a cusp from
    // a real corner without depending on that endpoint error.
    if tangent_carriers(previous, next) || cross.abs() <= TURN_EPS {
        return (dot >= 0.).then_some(0.);
    }
    let turn = (inward * cross).atan2(dot);
    (turn >= 0.).then_some(turn)
}

fn tangent_carriers(a: &Seg2, b: &Seg2) -> bool {
    match (*a, *b) {
        (Seg2::Arc { center: a, radius: ra, .. }, Seg2::Arc { center: b, radius: rb, .. }) => {
            let distance = (a.x - b.x).hypot(a.y - b.y);
            (distance - (ra + rb)).abs() <= RESERVE || (distance - (ra - rb).abs()).abs() <= RESERVE
        }
        (Seg2::Line { a, b }, Seg2::Arc { center, radius, .. }) | (Seg2::Arc { center, radius, .. }, Seg2::Line { a, b }) => {
            let (dx, dy) = (b.x - a.x, b.y - a.y);
            let distance = ((center.y - a.y) * dx - (center.x - a.x) * dy).abs() / dx.hypot(dy);
            (distance - radius).abs() <= RESERVE
        }
        _ => false,
    }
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

    // The support carriers are tangent even when the endpoint angles returned
    // by a Boolean differ from their exact tangent angles. The two positive
    // errors would previously have manufactured a convex turn and a cap.
    #[test]
    fn tangent_support_noise_does_not_make_a_corner_cap() {
        let radius = 0.075;
        let line = |x, y| Seg2::Line { a: Vec2::new(x, y), b: Vec2::new(x + 1., y) };
        let arc = |x, y, radius, start, sweep| Seg2::Arc { center: Vec2::new(x, y), radius, start, sweep };
        for delta in [1e-7_f64, 0., -1e-7] {
            let middle = arc(1., -radius, radius, FRAC_PI_2 + delta, -2. * delta.abs().max(f64::EPSILON));
            let straight_supports = [line(0., 0.), middle, line(1., 0.)];
            assert!(!cap_supports(straight_supports.iter(), Vec2::new(0., radius), radius, -0.5, 30_f64.to_radians()));

            // Two nested void circles have a smooth join at their top.
            // Externally tangent void circles instead have opposed tangents.
            let nested = arc(1., -2. * radius, 2. * radius, FRAC_PI_2, -0.5);
            let opposing = arc(1., radius, radius, -FRAC_PI_2, -0.5);
            let a = support(&middle, Vec2::new(0., radius), 1.).map(|side| side.start);
            let b = support(&nested, Vec2::new(0., radius), 1.).map(|side| side.start);
            let c = support(&opposing, Vec2::new(0., radius), 1.).map(|side| side.start);
            let (Some(a), Some(b), Some(c)) = (a, b, c) else { panic!("all test arcs must be void-side supports") };
            assert_eq!(support_turn(&nested, b, &middle, a, 1.), Some(0.));
            assert_eq!(support_turn(&opposing, c, &middle, a, 1.), None);
        }
    }

    #[test]
    fn two_tangent_regrowth_runs_are_a_web_not_a_cap() {
        let radius: f64 = 0.075;
        let void_radius: f64 = 0.5;
        let half_pitch: f64 = 0.55;
        let y = ((void_radius + radius).powi(2) - half_pitch.powi(2)).sqrt();
        let a = y.atan2(half_pitch);
        let arc = |x, y, radius, start, end| Seg2::Arc { center: Vec2::new(x, y), radius, start, sweep: end - start };
        // Follow the left clearance, lower opening disk, right clearance and
        // upper opening disk. Split that last disk to exercise cyclic grouping.
        let mut segs = [
            arc(-half_pitch, 0., void_radius, a, -a),
            arc(0., -y, radius, PI - a, a),
            arc(half_pitch, 0., void_radius, PI + a, PI - a),
            arc(0., y, radius, -a, -FRAC_PI_2),
            arc(0., y, radius, -FRAC_PI_2, a - PI),
        ];
        for _ in 0..segs.len() {
            assert!(!corner_cap(&segs, radius, 30_f64.to_radians()));
            segs.rotate_left(1);
        }
    }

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
