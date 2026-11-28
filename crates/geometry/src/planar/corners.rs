use super::{Regions, invalid, kernel_error};
use crate::Result;
use pcbcraft_units::NM_PER_MM;
use solidcore_record::{Seg2, Vec2};

impl Regions {
    /// Return convex material corners strictly below the limit, in board nanometres.
    /// Use exact line/arc endpoint tangents, not chords from the display mesh. Concave
    /// corners and smooth joins are not copper tips; a hole has material on its outside.
    pub fn corners_below(&self, limit_deg: f64) -> Result<Vec<[f64; 2]>> {
        if !(0. ..=180.).contains(&limit_deg) {
            return Err(invalid("the corner angle limit must be 0–180 degrees"));
        }
        super::guard("planar corners", || self.material_corners_below(limit_deg.to_radians()))
    }

    /// Compare directed tangent and curvature in the frame of each oriented boundary.
    fn material_corners_below(&self, limit: f64) -> Result<Vec<[f64; 2]>> {
        let mut points = Vec::new();
        for region in &self.regions {
            for (index, lp) in region.loops().enumerate() {
                let ccw = solidcore_convert::loop2(lp)
                    .signed_area()
                    .map_err(kernel_error)?
                    .sign()
                    .ok_or_else(|| invalid("indeterminate contour winding"))?;
                let left_is_material = ccw == (index == 0);
                let mut ends = lp.segs.iter().map(endpoints);
                if let Some(first) = ends.next() {
                    let first = first?;
                    let mut previous = first;
                    for next in ends.chain(std::iter::once(Ok(first))) {
                        let next = next?;
                        let (a, b) = (previous.end_tangent, next.start_tangent);
                        let cross = a.x * b.y - a.y * b.x;
                        let dot = a.x * b.x + a.y * b.y;
                        let side = if left_is_material { 1. } else { -1. };
                        let angle = if dot < 0. && cross.abs() <= 1e-12 {
                            // Along the outgoing tangent the incoming branch runs backwards.
                            // Their transverse separation has the sign of the sum of the two
                            // directed curvatures. They enclose a vanishing material wedge
                            // only if that separation closes on the material side.
                            let k = previous.curvature + next.curvature;
                            let reserve = 1e-12 * (previous.curvature.abs() + next.curvature.abs());
                            (side * k < -reserve).then_some(0.)
                        } else {
                            let convex_turn = side * cross;
                            (convex_turn > 0.).then(|| convex_turn.atan2(-dot))
                        };
                        if angle.is_some_and(|value| value + 1e-12 < limit) {
                            points.push([next.start.x * NM_PER_MM as f64, next.start.y * NM_PER_MM as f64]);
                        }
                        previous = next;
                    }
                }
            }
        }
        Ok(points)
    }
}

#[derive(Clone, Copy)]
struct Endpoints {
    start: Vec2,
    start_tangent: Vec2,
    end_tangent: Vec2,
    curvature: f64,
}

/// Represent directed tangents at both ends. Unknown curve types are not silently treated
/// as smooth or tessellated; callers can report an incomplete check instead.
fn endpoints(segment: &Seg2) -> Result<Endpoints> {
    match *segment {
        Seg2::Line { a, b } => {
            let delta = b - a;
            let length = delta.x.hypot(delta.y);
            if length == 0. {
                return Err(invalid("zero-length line in copper corner check"));
            }
            let tangent = Vec2::new(delta.x / length, delta.y / length);
            Ok(Endpoints { start: a, start_tangent: tangent, end_tangent: tangent, curvature: 0. })
        }
        Seg2::Arc { center, radius, start, sweep } => {
            let tangent = |angle: f64| Vec2::new(-angle.sin() * sweep.signum(), angle.cos() * sweep.signum());
            Ok(Endpoints {
                start: center + Vec2::new(start.cos() * radius, start.sin() * radius),
                start_tangent: tangent(start),
                end_tangent: tangent(start + sweep),
                curvature: sweep.signum() / radius,
            })
        }
        _ => Err(invalid("unsupported curve in copper corner check")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planar::Operation;

    /// The same wedge is a copper tip when filled but a reflex corner when cut out.
    /// The angle cutoff and rounded analytic joins do not depend on display sampling.
    #[test]
    fn corners_below_distinguishes_copper_from_void_and_smooth_arcs() -> Result<()> {
        let wedge = Regions::polygon(&[[1_000_000, 1_000_000], [3_000_000, 1_000_000], [1_000_000, 1_530_000]])?;
        assert!(wedge.corners_below(14.)?.is_empty());
        let corners = wedge.corners_below(16.)?;
        assert_eq!(corners.len(), 1);
        let [x, y] = corners[0];
        assert!((x - 3_000_000.).abs() < 0.1 && (y - 1_000_000.).abs() < 0.1);
        let board = Regions::polygon(&[[0, 0], [5_000_000, 0], [5_000_000, 5_000_000], [0, 5_000_000]])?;
        assert!(board.boolean(&wedge, Operation::Difference)?.corners_below(30.)?.is_empty());
        assert!(Regions::rounded_core(&[[0, 0], [1_000_000, 0]], 100_000.)?.corners_below(30.)?.is_empty());
        assert!(wedge.corners_below(f64::NAN).is_err());
        Ok(())
    }

    /// A reversed tangent is a tip only when the material, not the void, narrows to zero.
    #[test]
    fn tangent_copper_cusps_are_not_tangent_void_cracks() -> Result<()> {
        use solidcore_record::{Loop2, Region2};
        use std::f64::consts::{FRAC_PI_2, PI, TAU};

        // Synthetic analytic contours preserve the exact tangent junctions, even if a
        // Boolean would instead represent two touching lobes with separate loops.
        let region = |segs| Regions { regions: vec![Region2 { outer: Loop2 { segs }, holes: Vec::new() }], ..Regions::default() };
        let zero = Vec2::new(0., 0.);
        let copper = region(vec![
            Seg2::Line { a: zero, b: Vec2::new(1., 0.) },
            Seg2::Arc { center: Vec2::new(1., 1.), radius: 1., start: -FRAC_PI_2, sweep: -FRAC_PI_2 },
            Seg2::Line { a: Vec2::new(0., 1.), b: zero },
        ]);
        let tips = copper.corners_below(1.)?;
        assert_eq!(tips.len(), 2, "{tips:?}");
        let nm = NM_PER_MM as f64;
        for [x, y] in [[nm, 0.], [0., nm]] {
            assert!(tips.iter().any(|p| (p[0] - x).hypot(p[1] - y) < 0.1), "{tips:?}");
        }
        assert!(copper.corners_below(0.)?.is_empty());

        let void = region(vec![
            Seg2::Arc { center: zero, radius: 1., start: 0., sweep: TAU },
            Seg2::Arc { center: Vec2::new(2., 0.), radius: 1., start: PI, sweep: TAU },
        ]);
        assert!(void.corners_below(30.)?.is_empty());
        Ok(())
    }
}
