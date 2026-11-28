//! Read-only shape diagnostics on retained analytic fill, not the authored outline or mesh.
use super::{Problem, ProblemKind, lost_in_windows, neck_erosion_nm, open_island};
use crate::schematic::Point;
use pcbcraft_geometry::planar::{Regions, TOLERANCE_NM};
use uuid::Uuid;

/// Default PCBcraft fill-angle policy, not a claim about any fabricator's capability.
const MIN_ANGLE_DEG: f64 = 30.;

/// Report on each retained island independently. A geometry refusal leaves the fill valid
/// and reports the incomplete rule without erasing other findings.
pub(super) fn check_island(zone: Uuid, region: &Regions, width_nm: i64, anchor: Point, problems: &mut Vec<Problem>) {
    let mut report = |kind, at, message| problems.push(Problem { kind, zone, message, at, items: Vec::new() });
    match region.corners_below(MIN_ANGLE_DEG) {
        Ok(points) => {
            for [x, y] in points {
                report(ProblemKind::AcuteAngle, point(x, y), format!("Filled copper has a corner below {MIN_ANGLE_DEG}°."));
            }
        }
        Err(err) => report(ProblemKind::ShapeCheckUnavailable, anchor, format!("Could not check filled copper angles: {err}")),
    }
    if width_nm > 0 {
        match slivers(region, width_nm) {
            Ok(points) => {
                for at in points {
                    report(ProblemKind::Sliver, at, format!("Filled copper has a sliver or neck below {width_nm} nm."));
                }
            }
            Err(err) => report(ProblemKind::ShapeCheckUnavailable, anchor, format!("Could not check filled copper width: {err}")),
        }
    }
}

/// Inspect opening losses without rebuilding or editing the retained fill. A dense
/// assembled face can exceed the whole-profile budget even though each crop is valid.
fn slivers(region: &Regions, width_nm: i64) -> Result<Vec<Point>, String> {
    let radius = neck_erosion_nm(width_nm);
    let (disappeared, lost) = match open_island(region, radius) {
        Ok((opened, removed)) => (opened.is_empty(), removed.islands().collect()),
        Err(_) => (false, lost_in_windows(region, radius, 0, None)?),
    };
    let mut points = Vec::new();
    for removed in &lost {
        let bounds = removed.bounds_nm().ok_or("Removed copper has no bounds.")?;
        let [x0, y0, x1, y1] = bounds;
        let at = point((x0 + x1) / 2., (y0 + y1) / 2.);
        if disappeared {
            points.push(at);
            continue;
        }
        let Some(perimeter) = removed.opening_scrap_perimeter_nm(radius, MIN_ANGLE_DEG).map_err(|e| e.to_string())? else { continue };
        let area = removed.area().map_err(|e| e.to_string())?;
        // Opening at the rule radius already tests width. A real non-cap loss
        // can be short and leave connectivity unchanged (for example, a stub).
        // Use perimeter only to reject tolerance-scale fringes: for a long thin
        // strip, area divided by half its perimeter approximates its thickness.
        if area.value_nm2 - area.error_bound_nm2 > TOLERANCE_NM * perimeter / 2. {
            points.push(at);
        }
    }
    Ok(points)
}

/// Round a bounded analytic location only at the report boundary, not during measurement.
fn point(x: f64, y: f64) -> Point {
    Point { x_nm: x.round() as i64, y_nm: y.round() as i64 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1 nm deficit removes a thin strip entirely, whereas an equal-width strip
    /// keeps its copper except for small rounds at its four corners.
    #[test]
    fn sliver_check_distinguishes_the_first_rejected_integer_width() -> Result<(), String> {
        let strip = |width| Regions::polygon(&[[0, 0], [1_000_000, 0], [1_000_000, width], [0, width]]).map_err(|e| e.to_string());
        assert_eq!(slivers(&strip(149_999)?, 150_000)?, vec![Point { x_nm: 500_000, y_nm: 75_000 }]);
        assert!(slivers(&strip(150_000)?, 150_000)?.is_empty());
        Ok(())
    }

    /// Opening cuts one short web in each fixture without disconnecting the plane.
    #[test]
    fn sliver_check_locates_short_webs_that_merge_holes_without_splitting_copper() -> Result<(), String> {
        use super::super::{clip, rect};
        use pcbcraft_geometry::planar::Operation;

        let stock = rect([0, 0, 2_000_000, 2_000_000])?;
        // A 50 x 80 µm web. The opening can join the two voids (or join one to
        // the exterior) even though copper still connects around the other sides.
        let left = rect([600_000, 960_000, 975_000, 1_040_000])?;
        let right = rect([1_025_000, 960_000, 1_400_000, 1_040_000])?;
        let edge = rect([50_000, 960_000, 425_000, 1_040_000])?;
        let two = clip(&clip(&stock, &left, Operation::Difference)?, &right, Operation::Difference)?;
        let one = clip(&stock, &edge, Operation::Difference)?;
        for (region, holes, expected_x) in [(two, 2, 1_000_000), (one, 1, 25_000)] {
            assert_eq!((region.region_count(), region.hole_count()), (1, holes));
            let (opened, _) = open_island(&region, neck_erosion_nm(150_000))?;
            assert_eq!((opened.region_count(), opened.hole_count()), (1, holes - 1));
            let mut problems = Vec::new();
            check_island(Uuid::nil(), &region, 150_000, Point { x_nm: 0, y_nm: 0 }, &mut problems);
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert!(matches!(problems[0].kind, ProblemKind::Sliver), "{problems:?}");
            assert!((problems[0].at.x_nm - expected_x).abs() <= 1, "{problems:?}");
        }
        Ok(())
    }
}
