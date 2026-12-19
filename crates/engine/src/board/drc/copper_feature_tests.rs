//! Optional minimum connection width and copper sliver rules: pour necks, pad-to-pour necks,
//! ring pinches, isolated strips, sharp protruding wedges, mask-layer exclusion, inner layers,
//! persistence, request overrides, read-only guarantee and resumable `CheckJob` parity.
use super::*;
use crate::board::{
    drawing::ADD_DRAWING,
    fill::REFILL_ZONES,
    rules::Values,
    setup::LayerPurpose,
    track::tests::{copper_layers, view},
    zones::{ADD_ZONE, Connection, Options},
};
use crate::persistence::{decode_documents, encode_documents};
use crate::{ADD_TRACKS, ADD_VIA, INITIALIZE_BOARD_SETUP, SET_RULES};
use serde_json::json;

const MM: i64 = 1_000_000;

/// A four-layer board with a closed 40 mm × 40 mm outline and one net target for zones.
fn board_with_net() -> (Session, serde_json::Value) {
    let mut s = Session::default();
    s.apply("project.new", &json!({"create_board":true})).unwrap();
    s.apply(INITIALIZE_BOARD_SETUP, &json!({"copper_layers":4,"expected_revision":s.revision()})).unwrap();
    let outline_layer = view(&s).layers().into_iter().find(|l| l.purpose == LayerPurpose::Outline).unwrap().id;
    let pts = [[0, 0], [40 * MM, 0], [40 * MM, 40 * MM], [0, 40 * MM]].map(|[x_nm, y_nm]| Point { x_nm, y_nm });
    s.apply(ADD_DRAWING, &json!({"layer":outline_layer,"points":pts,"closed":true,"expected_revision":s.revision()})).unwrap();
    // Place two resistors on the far side of the board and connect their pin 1 so they share a net.
    s.apply(crate::PLACE_RESISTOR, &json!({"x_nm":0,"y_nm":0,"expected_revision":s.revision()})).unwrap();
    s.apply(crate::PLACE_RESISTOR, &json!({"x_nm":10 * MM,"y_nm":0,"expected_revision":s.revision()})).unwrap();
    let symbols: Vec<_> = s.project().unwrap().symbols.iter().map(|sym| sym.id()).collect();
    s.apply(
        crate::CONNECT_PINS,
        &json!({"from":{"symbol":symbols[0],"terminal":"1"},"to":{"symbol":symbols[1],"terminal":"1"},"expected_revision":s.revision()}),
    )
    .unwrap();
    let components: Vec<_> = s.project().unwrap().components().map(|c| c.id()).collect();
    let definition = crate::board::definition::basic_components("resistor-0603").unwrap();
    for (idx, component) in components.into_iter().enumerate() {
        s.apply(
            crate::ASSIGN_FOOTPRINT,
            &json!({
                "component":component,
                "library":definition.library,
                "definition":definition.id,
                "definition_revision":definition.revision,
                "mapping":{"1":"1","2":"2"},
                "expected_revision":s.revision()
            }),
        )
        .unwrap();
        s.apply(
            crate::PLACE_ASSIGNED_FOOTPRINT,
            &json!({"component":component,"x_nm":32 * MM,"y_nm":(32 + idx as i64 * 4) * MM,"expected_revision":s.revision()}),
        )
        .unwrap();
    }
    s.apply(crate::board::update::INITIALIZE_BASELINE, &json!({"expected_revision":s.revision()})).unwrap();
    let fp = view(&s).footprints().next().unwrap().id;
    let pad_name = format!("{fp}:1");
    let target = view(&s).net_class_target_for_copper(&pad_name).unwrap().unwrap();
    (s, json!(target))
}

/// Add a copper zone polygon on `layer` and pour zones.
fn add_zone(s: &mut Session, layer: Uuid, target: &serde_json::Value, pts: &[[i64; 2]], holes: &[Vec<[i64; 2]>], options: Options) -> String {
    let before: std::collections::BTreeSet<_> = view(s).zones().iter().map(|z| z.id).collect();
    let points: Vec<_> = pts.iter().map(|&[x_nm, y_nm]| Point { x_nm, y_nm }).collect();
    let hole_pts: Vec<Vec<_>> = holes.iter().map(|h| h.iter().map(|&[x_nm, y_nm]| Point { x_nm, y_nm }).collect()).collect();
    let mut params = json!({
        "layer":layer,
        "target":target,
        "points":points,
        "options":options,
        "expected_revision":s.revision()
    });
    if !hole_pts.is_empty() {
        params["holes"] = json!(hole_pts);
    }
    s.apply(ADD_ZONE, &params).unwrap();
    let zone_id = view(s).zones().iter().find(|z| !before.contains(&z.id)).unwrap().id.to_string();
    assert_eq!(s.execute(REFILL_ZONES, &json!({})).unwrap()["zone_fill"]["result"]["state"], "ready");
    zone_id
}

fn check(s: &Session, overrides: serde_json::Value) -> serde_json::Value {
    s.check_design(&overrides).unwrap()
}

fn findings<'a>(report: &'a serde_json::Value, kind: &str) -> Vec<&'a serde_json::Value> {
    report["violations"].as_array().unwrap().iter().filter(|v| v["kind"] == kind).collect()
}

fn set_rules(s: &mut Session, rules: serde_json::Value, features: Option<serde_json::Value>) -> Result<u64, CommandError> {
    let board = s.project().unwrap().board_target().unwrap().board;
    let mut params = json!({"board":board,"expected_revision":s.revision(),"rules":rules});
    if let Some(features) = features {
        params["copper_features"] = features;
    }
    s.apply(SET_RULES, &params)
}

fn inner_layer(s: &Session) -> (Uuid, String) {
    let layer = view(s).layers().into_iter().find(|l| l.purpose == LayerPurpose::Copper && l.side.is_none()).unwrap();
    (layer.id, layer.name)
}

/// A pour neck of 0.08 mm joining two wide copper lobes triggers one `connection_width` finding
/// at the narrowest throat with a 0.10 mm rule, and passes at equality (0.08 mm).
#[test]
fn pour_neck_flags_connection_width_and_accepts_equality() {
    let (mut s, target) = board_with_net();
    let top = copper_layers(&s)[0];
    // Dumbbell: left lobe [5..9, 5..9] mm, neck [9..11, 6.96..7.04] mm (width 0.08 mm), right lobe [11..15, 5..9] mm.
    let dumbbell = [
        [5 * MM, 5 * MM],
        [9 * MM, 5 * MM],
        [9 * MM, 6_960_000],
        [11 * MM, 6_960_000],
        [11 * MM, 5 * MM],
        [15 * MM, 5 * MM],
        [15 * MM, 9 * MM],
        [11 * MM, 9 * MM],
        [11 * MM, 7_040_000],
        [9 * MM, 7_040_000],
        [9 * MM, 9 * MM],
        [5 * MM, 9 * MM],
    ];
    let zone_id = add_zone(
        &mut s,
        top,
        &target,
        &dumbbell,
        &[],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );

    let report = check(&s, json!({"min_connection_width_nm":100_000}));
    let found = findings(&report, "connection_width");
    assert_eq!(found.len(), 1, "{report:#}");
    assert_eq!(found[0]["items"], json!([zone_id]));
    assert_eq!(found[0]["message"], "Copper connection width 0.080 mm on Top is below the 0.100 mm rule");
    let at_x = found[0]["at"]["x_nm"].as_i64().unwrap();
    let at_y = found[0]["at"]["y_nm"].as_i64().unwrap();
    assert!((9 * MM..=11 * MM).contains(&at_x), "marker x={at_x} should lie in neck [9..11] mm");
    assert!((at_y - 7 * MM).abs() <= 2_000, "marker y={at_y} should lie at neck center 7.000 mm");
    assert_eq!(report["copper_features"], json!({"min_connection_width_nm":100_000}));
    assert_eq!(report["sources"]["min_connection_width_nm"]["kind"], "request");
    // A neck bridging two wide lobes must not double-report as a copper sliver.
    let both = check(&s, json!({"min_connection_width_nm":100_000,"min_copper_sliver_nm":100_000}));
    assert_eq!(findings(&both, "connection_width").len(), 1, "{both:#}");
    assert!(findings(&both, "copper_sliver").is_empty(), "{both:#}");
    // Equality passes.
    assert!(findings(&check(&s, json!({"min_connection_width_nm":80_000})), "connection_width").is_empty());
}

#[test]
fn limit_width_shoulders_still_anchor_a_narrow_connection() {
    let (mut s, target) = board_with_net();
    let top = copper_layers(&s)[0];
    let dumbbell = [
        [5 * MM, 5 * MM],
        [6 * MM, 5 * MM],
        [6 * MM, 5_025_000],
        [7 * MM, 5_025_000],
        [7 * MM, 5 * MM],
        [8 * MM, 5 * MM],
        [8 * MM, 5_150_000],
        [7 * MM, 5_150_000],
        [7 * MM, 5_125_000],
        [6 * MM, 5_125_000],
        [6 * MM, 5_150_000],
        [5 * MM, 5_150_000],
    ];
    let solid = || Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() };
    let zone_id = add_zone(&mut s, top, &target, &dumbbell, &[], solid());
    let uniform = [[5 * MM, 7 * MM], [8 * MM, 7 * MM], [8 * MM, 7_150_000], [5 * MM, 7_150_000]];
    add_zone(&mut s, top, &target, &uniform, &[], solid());
    for (limit, count) in [(150_000, 1), (100_000, 0), (100_001, 1)] {
        let params = json!({"min_connection_width_nm":limit});
        let report = check(&s, params.clone());
        let found = findings(&report, "connection_width");
        assert_eq!(found.len(), count, "limit={limit}, found={found:?}");
        if let Some(v) = found.first() {
            assert_eq!(v["items"], json!([zone_id]));
            assert_eq!(v["at"], json!({"x_nm":6_500_000,"y_nm":5_075_000}), "limit={limit}, v={v}");
        }
        let mut job = s.design_check_job(&params).unwrap();
        while !job.step(1) {}
        assert_eq!(serde_json::to_value(job.take_report().unwrap()).unwrap(), report);
    }
}

#[test]
fn offset_neck_uses_the_only_fitting_center_on_each_shoulder() {
    let (mut s, target) = board_with_net();
    let top = copper_layers(&s)[0];
    let outline = [
        [5 * MM, 5 * MM],
        [6 * MM, 5 * MM],
        [6 * MM, 5_000_250],
        [7 * MM, 5_000_250],
        [7 * MM, 5 * MM],
        [8 * MM, 5 * MM],
        [8 * MM, 5_150_000],
        [7 * MM, 5_150_000],
        [7 * MM, 5_149_250],
        [6 * MM, 5_149_250],
        [6 * MM, 5_150_000],
        [5 * MM, 5_150_000],
    ];
    let id = add_zone(
        &mut s,
        top,
        &target,
        &outline,
        &[],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );
    for (limit, count) in [(150_000, 1), (149_000, 0)] {
        let params = json!({"min_connection_width_nm":limit});
        let report = check(&s, params.clone());
        let found = findings(&report, "connection_width");
        assert_eq!(found.len(), count, "{report:#}");
        if let Some(v) = found.first() {
            assert_eq!(v["items"], json!([id]));
            assert_eq!(v["at"], json!({"x_nm":6_500_000,"y_nm":5_074_750}));
            assert_eq!(v["message"], "Copper connection width 0.149 mm on Top is below the 0.150 mm rule");
        }
        let mut job = s.design_check_job(&params).unwrap();
        while !job.step(1) {}
        assert_eq!(serde_json::to_value(job.take_report().unwrap()).unwrap(), report);
    }
}

#[test]
fn mixed_and_near_limit_necks_keep_independent_markers() {
    for widths in [vec![400_000, 100_000, 400_000, 100_000, 150_000], vec![150_000, 149_000, 150_000], vec![150_000, 149_999, 150_000]] {
        let (mut s, target) = board_with_net();
        let top = copper_layers(&s)[0];
        let mut outline = Vec::new();
        for (i, &width) in widths.iter().enumerate() {
            let x = (5 + i as i64) * MM;
            let y = 5_075_000 - width / 2;
            outline.extend([[x, y], [x + MM, y]]);
        }
        for (i, &width) in widths.iter().enumerate().rev() {
            let x = (5 + i as i64) * MM;
            let y = 5_075_000 - width / 2 + width;
            if outline.last().unwrap()[1] == y {
                outline.pop();
            } else {
                outline.push([x + MM, y]);
            }
            outline.push([x, y]);
        }
        let id = add_zone(
            &mut s,
            top,
            &target,
            &outline,
            &[],
            Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
        );
        let params = json!({"min_connection_width_nm":150_000});
        let report = check(&s, params.clone());
        let found = findings(&report, "connection_width");
        assert_eq!(found.len(), widths.len() / 2, "{widths:?}: {report:#}");
        for i in (1..widths.len()).step_by(2) {
            let x = (5 + i as i64) * MM + MM / 2;
            assert!(
                found.iter().any(|v| v["items"] == json!([id]) && v["at"]["x_nm"] == x && (v["at"]["y_nm"].as_i64().unwrap() - 5_075_000).abs() <= 1),
                "{found:?}"
            );
        }
        let mut job = s.design_check_job(&params).unwrap();
        while !job.step(1) {}
        assert_eq!(serde_json::to_value(job.take_report().unwrap()).unwrap(), report);
    }
}

/// A pad-to-pour thermal relief with 0.10 mm spokes fails a 0.15 mm minimum connection width
/// rule and passes at 0.10 mm.
#[test]
fn pad_to_pour_thermal_neck_flags_connection_width() {
    let (mut s, target) = board_with_net();
    let top = copper_layers(&s)[0];
    // Surround the resistor at (32, 32) mm with a thermal-relief zone whose spoke width is 0.10 mm.
    let box_pts = [[26 * MM, 26 * MM], [38 * MM, 26 * MM], [38 * MM, 38 * MM], [26 * MM, 38 * MM]];
    add_zone(
        &mut s,
        top,
        &target,
        &box_pts,
        &[],
        Options {
            connection: Connection::Thermal,
            thermal_gap_nm: 300_000,
            spoke_width_nm: 100_000,
            min_island_area_nm2: 0,
            min_width_nm: 0,
            ..Options::default()
        },
    );

    let report = check(&s, json!({"min_connection_width_nm":150_000}));
    let found = findings(&report, "connection_width");
    assert!(!found.is_empty(), "expected thermal spoke neck findings: {report:#}");
    for violation in &found {
        assert!(violation["message"].as_str().unwrap().contains("0.100 mm"), "{violation:#}");
        assert!(violation["message"].as_str().unwrap().contains("0.150 mm"), "{violation:#}");
    }
    assert!(findings(&check(&s, json!({"min_connection_width_nm":100_000})), "connection_width").is_empty());
}

/// A solid pour that meets a pad through a 0.10 mm neck (or a 0.10 mm track joining two pads)
/// fails a 0.15 mm minimum connection width rule and passes at 0.10 mm.
#[test]
fn narrow_track_bridge_between_pads_flags_connection_width() {
    let (mut s, _target) = board_with_net();
    let top = copper_layers(&s)[0];
    // Connect the two resistor pad-1 lands (at y = 32 mm and y = 36 mm) with a 0.10 mm track.
    let pads: Vec<_> = view(&s)
        .footprints()
        .flat_map(|fp| {
            let id = fp.id.clone();
            fp.pads.into_iter().filter(|pad| pad.number == "1").map(move |pad| (id.clone(), pad.center))
        })
        .collect();
    assert_eq!(pads.len(), 2);
    s.apply(
        ADD_TRACKS,
        &json!({
            "layer":top,
            "width_nm":100_000,
            "points":[{"x_nm":pads[0].1.x_nm,"y_nm":pads[0].1.y_nm},{"x_nm":pads[1].1.x_nm,"y_nm":pads[1].1.y_nm}],
            "expected_revision":s.revision()
        }),
    )
    .unwrap();
    let report = check(&s, json!({"min_connection_width_nm":150_000}));
    let found = findings(&report, "connection_width");
    assert_eq!(found.len(), 1, "{report:#}");
    assert_eq!(found[0]["message"], "Copper connection width 0.100 mm on Top is below the 0.150 mm rule");
    assert!(findings(&check(&s, json!({"min_connection_width_nm":100_000})), "connection_width").is_empty());
}

/// A single copper ring pinched to 0.08 mm on one side around an internal cutout is still
/// detected as one `connection_width` violation (even though the opened body stays one island).
#[test]
fn ring_pinch_around_cutout_flags_connection_width() {
    let (mut s, target) = board_with_net();
    let top = copper_layers(&s)[0];
    let outer = [[5 * MM, 5 * MM], [15 * MM, 5 * MM], [15 * MM, 15 * MM], [5 * MM, 15 * MM]];
    // Hole reaches within 0.08 mm of the right outer edge (x = 14.92 mm vs 15.00 mm).
    let hole = vec![[8 * MM, 8 * MM], [14_920_000, 8 * MM], [14_920_000, 12 * MM], [8 * MM, 12 * MM]];
    add_zone(
        &mut s,
        top,
        &target,
        &outer,
        &[hole],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );
    let report = check(&s, json!({"min_connection_width_nm":100_000}));
    let found = findings(&report, "connection_width");
    assert_eq!(found.len(), 1, "{report:#}");
    assert_eq!(found[0]["message"], "Copper connection width 0.080 mm on Top is below the 0.100 mm rule");
    let at_x = found[0]["at"]["x_nm"].as_i64().unwrap();
    assert!((at_x - 14_960_000).abs() <= 2_000, "marker x={at_x} should sit in the 0.08 mm wall");
    assert!(findings(&check(&s, json!({"min_connection_width_nm":80_000})), "connection_width").is_empty());
}

/// An isolated 0.08 mm copper strip triggers one `copper_sliver` finding at its center under
/// a 0.10 mm rule and passes at 0.08 mm.
#[test]
fn isolated_copper_strip_flags_copper_sliver() {
    let (mut s, target) = board_with_net();
    let top = copper_layers(&s)[0];
    let strip = [[6 * MM, 10 * MM], [12 * MM, 10 * MM], [12 * MM, 10_080_000], [6 * MM, 10_080_000]];
    let zone_id = add_zone(
        &mut s,
        top,
        &target,
        &strip,
        &[],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );

    let report = check(&s, json!({"min_copper_sliver_nm":100_000}));
    let found = findings(&report, "copper_sliver");
    assert_eq!(found.len(), 1, "{report:#}");
    assert_eq!(found[0]["items"], json!([zone_id]));
    assert_eq!(found[0]["message"], "Copper sliver width 0.080 mm on Top is below the 0.100 mm rule");
    assert_eq!(found[0]["at"], json!({"x_nm":9 * MM,"y_nm":10_040_000}));
    assert_eq!(report["copper_features"], json!({"min_copper_sliver_nm":100_000}));
    assert_eq!(report["sources"]["min_copper_sliver_nm"]["kind"], "request");
    assert!(findings(&check(&s, json!({"min_copper_sliver_nm":80_000})), "copper_sliver").is_empty());
}

/// At equality the only fitting disk touches all four sides. The center of a slightly
/// eroded trapezoid's bounds is not the center of that disk.
#[test]
fn asymmetric_island_accepts_collapsed_core_at_equality() {
    let (mut s, target) = board_with_net();
    let top = copper_layers(&s)[0];
    let points = [[0, 0], [300_000, 0], [150_000, 200_000], [0, 200_000]].map(|[x, y]| [6 * MM + x, 10 * MM + y]);
    let id = add_zone(
        &mut s,
        top,
        &target,
        &points,
        &[],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );
    assert!(findings(&check(&s, json!({"min_copper_sliver_nm":200_000})), "copper_sliver").is_empty());
    let report = check(&s, json!({"min_copper_sliver_nm":200_001}));
    let found = findings(&report, "copper_sliver");
    assert_eq!(found.len(), 1, "{report:#}");
    assert_eq!(found[0]["items"], json!([id]));
}

/// Both a sharp standalone copper wedge (~0.05 mm) and a sharp wedge protruding from a wide
/// copper pour trigger `copper_sliver`, while normal 90° and 45° corners stay quiet.
#[test]
fn sharp_wedges_flag_copper_sliver_while_normal_corners_pass() {
    let (mut s, target) = board_with_net();
    let top = copper_layers(&s)[0];
    // Standalone 0.05 mm base × 2.0 mm triangular wedge.
    let standalone = [[5 * MM, 5 * MM], [7 * MM, 5_025_000], [5 * MM, 5_050_000]];
    add_zone(
        &mut s,
        top,
        &target,
        &standalone,
        &[],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );
    // Wide pour with normal 90° corners, one 45° corner, AND one sharp 0.05 mm × 1.5 mm protruding wedge.
    let pour_with_wedge = [
        [10 * MM, 10 * MM],
        [14 * MM, 10 * MM],
        [14 * MM, 11_975_000],
        [15_500_000, 12 * MM],
        [14 * MM, 12_025_000],
        [14 * MM, 14 * MM],
        [10 * MM, 14 * MM],
        [10 * MM, 12 * MM],
        [8 * MM, 10 * MM], // 45° corner at (8, 10) mm
    ];
    add_zone(
        &mut s,
        top,
        &target,
        &pour_with_wedge,
        &[],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );

    let report = check(&s, json!({"min_copper_sliver_nm":100_000}));
    let found = findings(&report, "copper_sliver");
    assert_eq!(found.len(), 2, "expected standalone wedge + protruding wedge only (not 90°/45° corners): {report:#}");
    assert!(found.iter().any(|v| v["at"]["x_nm"].as_i64().unwrap() < 8 * MM), "missing standalone wedge: {found:#?}");
    assert!(found.iter().any(|v| v["at"]["x_nm"].as_i64().unwrap() >= 14 * MM), "missing protruding wedge: {found:#?}");
}

/// A clean board with normal pads, tracks, vias, 90°/45° copper pours, and a narrow solder-mask
/// drawing produces zero `connection_width` and zero `copper_sliver` findings.
#[test]
fn clean_board_and_mask_layer_slivers_stay_quiet() {
    let (mut s, target) = board_with_net();
    let top = copper_layers(&s)[0];
    // Wide pour with 90° and 45° corners.
    let clean_pour = [[5 * MM, 5 * MM], [12 * MM, 5 * MM], [12 * MM, 12 * MM], [7 * MM, 12 * MM], [5 * MM, 10 * MM]];
    add_zone(
        &mut s,
        top,
        &target,
        &clean_pour,
        &[],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );
    // Normal 0.25 mm track and 0.6 mm via.
    s.apply(
        ADD_TRACKS,
        &json!({
            "layer":top,
            "width_nm":250_000,
            "points":[{"x_nm":16 * MM,"y_nm":8 * MM},{"x_nm":24 * MM,"y_nm":8 * MM}],
            "expected_revision":s.revision()
        }),
    )
    .unwrap();
    s.apply(ADD_VIA, &json!({"at":{"x_nm":24 * MM,"y_nm":8 * MM},"via_diameter_nm":600_000,"via_drill_nm":300_000,"expected_revision":s.revision()}))
        .unwrap();
    // Narrow 0.05 mm stroked strip on solder mask (must be ignored by copper sliver rule).
    if let Some(mask_layer) = view(&s).layers().into_iter().find(|l| l.purpose == LayerPurpose::Mask) {
        let mask_strip =
            [[20 * MM, 20 * MM], [24 * MM, 20 * MM], [24 * MM, 20_040_000], [20 * MM, 20_040_000]].map(|[x_nm, y_nm]| Point { x_nm, y_nm });
        s.apply(ADD_DRAWING, &json!({"layer":mask_layer.id,"points":mask_strip,"closed":true,"stroke_nm":50_000,"expected_revision":s.revision()}))
            .unwrap();
    }

    let report = check(&s, json!({"min_connection_width_nm":150_000,"min_copper_sliver_nm":150_000}));
    assert!(findings(&report, "connection_width").is_empty(), "{report:#}");
    assert!(findings(&report, "copper_sliver").is_empty(), "{report:#}");
}

/// Inner copper layers are checked and named in finding messages.
#[test]
fn inner_copper_layer_necks_and_slivers_are_checked() {
    let (mut s, target) = board_with_net();
    let (inner, inner_name) = inner_layer(&s);
    let strip = [[8 * MM, 8 * MM], [12 * MM, 8 * MM], [12 * MM, 8_070_000], [8 * MM, 8_070_000]];
    add_zone(
        &mut s,
        inner,
        &target,
        &strip,
        &[],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );
    let report = check(&s, json!({"min_copper_sliver_nm":100_000}));
    let found = findings(&report, "copper_sliver");
    assert_eq!(found.len(), 1, "{report:#}");
    assert!(found[0]["message"].as_str().unwrap().contains(&inner_name), "{found:#?}");
    assert!(found[0]["message"].as_str().unwrap().contains("0.070 mm"), "{found:#?}");
}

/// Unset rules add no findings, report fields or sources, and saved defaults without them keep
/// their exact bytes. Setting and clearing the rules round-trips and restores those bytes,
/// omitting `copper_features` keeps saved rules, and requests cannot weaken saved values.
#[test]
fn unset_copper_feature_rules_keep_reports_and_saved_bytes() {
    let (mut s, target) = board_with_net();
    let top = copper_layers(&s)[0];
    let strip = [[6 * MM, 10 * MM], [12 * MM, 10 * MM], [12 * MM, 10_080_000], [6 * MM, 10_080_000]];
    add_zone(
        &mut s,
        top,
        &target,
        &strip,
        &[],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );

    let report = check(&s, json!({}));
    assert!(report.get("copper_features").is_none());
    assert!(report["sources"].get("min_connection_width_nm").is_none());
    assert!(report["sources"].get("min_copper_sliver_nm").is_none());
    assert!(findings(&report, "connection_width").is_empty());
    assert!(findings(&report, "copper_sliver").is_empty());

    set_rules(&mut s, json!(Values::default()), None).unwrap();
    let plain = encode_documents(s.snapshot().unwrap()).unwrap();
    let path = crate::persistence::test_board_path(&plain);
    assert!(!String::from_utf8_lossy(&plain[&path]).contains("copper_features"));
    let revision = s.revision();
    set_rules(&mut s, json!(Values::default()), Some(json!({}))).unwrap();
    assert_eq!(s.revision(), revision, "empty copper_features on a board without them is no change");

    set_rules(&mut s, json!(Values::default()), Some(json!({"min_connection_width_nm":150_000,"min_copper_sliver_nm":100_000}))).unwrap();
    let saved = encode_documents(s.snapshot().unwrap()).unwrap();
    assert!(
        String::from_utf8_lossy(&saved[&path]).contains("\"copper_features\":{\"min_connection_width_nm\":150000,\"min_copper_sliver_nm\":100000}")
    );
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(encode_documents(reopened.clone()).unwrap(), saved);
    let effective = reopened.board_view(reopened.board_target().unwrap()).unwrap().effective_rules();
    assert_eq!((effective.copper_features.min_connection_width_nm, effective.copper_features.min_copper_sliver_nm), (Some(150_000), Some(100_000)));
    assert!(matches!(effective.sources["min_copper_sliver_nm"], crate::board::rules::Source::Board { .. }));

    let report = check(&s, json!({}));
    assert_eq!(findings(&report, "copper_sliver").len(), 1, "saved rules apply: {report:#}");
    assert!(s.check_design(&json!({"min_copper_sliver_nm":50_000})).is_err(), "a request cannot weaken a saved minimum");
    let tighter = check(&s, json!({"min_copper_sliver_nm":120_000}));
    assert_eq!(tighter["copper_features"]["min_copper_sliver_nm"], 120_000);
    assert_eq!(tighter["sources"]["min_copper_sliver_nm"]["kind"], "request");

    // Omitting `copper_features` on a later rules edit preserves the saved values.
    set_rules(&mut s, json!(Values { clearance_nm: 250_000, ..Values::default() }), None).unwrap();
    assert_eq!(view(&s).effective_rules().copper_features.min_connection_width_nm, Some(150_000));
    set_rules(&mut s, json!(Values::default()), Some(json!({}))).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), plain);

    for bad in
        [json!({"min_copper_sliver_nm":-1}), json!({"min_copper_sliver_nm":null}), json!({"min_copper_sliver_nm":"0.1 mm"}), json!({"other_nm":1})]
    {
        assert!(set_rules(&mut s, json!(Values::default()), Some(bad)).is_err());
    }
    assert!(set_rules(&mut s, json!(null), Some(json!({"min_copper_sliver_nm":1}))).is_err(), "copper_features needs board defaults");
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), plain);

    // Malformed persisted `copper_features` records are refused on load.
    let text = String::from_utf8(saved[&path].clone()).unwrap();
    let authored = "\"copper_features\":{\"min_connection_width_nm\":150000,\"min_copper_sliver_nm\":100000}";
    for bad in [
        "\"copper_features\":{}",
        "\"copper_features\":null",
        "\"copper_features\":{\"min_copper_sliver_nm\":-5}",
        "\"copper_features\":{\"min_copper_sliver_nm\":null}",
    ] {
        let mut documents = saved.clone();
        documents.insert(path.clone(), text.replacen(authored, bad, 1).into_bytes());
        assert!(decode_documents(&documents).is_err(), "malformed {bad} must fail on load");
    }
}

/// The resumable `CheckJob` agrees byte-for-byte with synchronous `check_design` at every
/// budget (`1`, `7`, `256`, `4096`), reports `"Copper features"` progress, leaves the board
/// read-only, and drops cleanly mid-phase without publishing a partial report.
#[test]
fn resumable_job_agrees_across_budgets_and_stays_read_only() {
    let (mut s, target) = board_with_net();
    let top = copper_layers(&s)[0];
    let dumbbell = [
        [5 * MM, 5 * MM],
        [9 * MM, 5 * MM],
        [9 * MM, 6_960_000],
        [11 * MM, 6_960_000],
        [11 * MM, 5 * MM],
        [15 * MM, 5 * MM],
        [15 * MM, 9 * MM],
        [11 * MM, 9 * MM],
        [11 * MM, 7_040_000],
        [9 * MM, 7_040_000],
        [9 * MM, 9 * MM],
        [5 * MM, 9 * MM],
    ];
    add_zone(
        &mut s,
        top,
        &target,
        &dumbbell,
        &[],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );
    let strip = [[6 * MM, 12 * MM], [12 * MM, 12 * MM], [12 * MM, 12_080_000], [6 * MM, 12_080_000]];
    add_zone(
        &mut s,
        top,
        &target,
        &strip,
        &[],
        Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
    );

    let before_bytes = encode_documents(s.snapshot().unwrap()).unwrap();
    let before_rev = s.revision();
    for (limit, count) in [(80_000, 0), (80_001, 1)] {
        let params = json!({"min_connection_width_nm":limit,"min_copper_sliver_nm":limit});
        let expected = s.check_design(&params).unwrap();
        assert_eq!(findings(&expected, "connection_width").len(), count, "{expected}");
        assert_eq!(findings(&expected, "copper_sliver").len(), count, "{expected}");
        let mut job = s.design_check_job(&params).unwrap();
        while !job.step(1) {}
        assert_eq!(serde_json::to_value(job.take_report().unwrap()).unwrap(), expected);
    }
    let params = json!({"min_connection_width_nm":100_000,"min_copper_sliver_nm":100_000});
    let expected = s.check_design(&params).unwrap();
    assert_eq!(findings(&expected, "connection_width").len(), 1);
    assert_eq!(findings(&expected, "copper_sliver").len(), 1);

    for budget in [1, 7, 256, 4096] {
        let mut job = s.design_check_job(&params).unwrap();
        let mut saw_stage = false;
        let mut steps = 0;
        while !job.step(budget) {
            if job.progress().stage == "Copper features" {
                saw_stage = true;
            }
            steps += 1;
            assert!(steps < 200_000, "budget={budget} failed to terminate");
            assert!(job.take_report().is_none());
            assert!(job.completed_source().is_none());
        }
        assert!(saw_stage || budget >= 256);
        assert!(job.completed_source().is_some());
        let report = job.take_report().unwrap();
        assert_eq!(serde_json::to_value(&report).unwrap(), expected, "budget={budget}");
    }

    // Cancelling mid-phase publishes nothing and leaves board bytes and revision untouched.
    let mut cancelled = s.design_check_job(&params).unwrap();
    while !cancelled.step(1) && cancelled.progress().stage != "Copper features" {}
    assert!(cancelled.take_report().is_none());
    drop(cancelled);
    assert_eq!(s.revision(), before_rev);
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before_bytes);
}

/// Free-ended dead-end stubs and protruding fingers separated from nearby copper by an air gap
/// must not produce false-positive `connection_width` findings even when `width < limit / 2`.
#[test]
fn free_ended_stubs_across_air_gaps_do_not_flag_connection_width() {
    for stub_end_x in [6_030_000_i64, 7_000_000_i64] {
        let (mut s, target) = board_with_net();
        let top = copper_layers(&s)[0];
        let outline = [
            [5_000_000, 5_000_000],
            [5_990_000, 5_000_000],
            [5_990_000, 5_025_000],
            [stub_end_x, 5_025_000],
            [stub_end_x, 5_020_000],
            [6_000_000, 5_020_000],
            [6_000_000, 5_000_000],
            [8_000_000, 5_000_000],
            [8_000_000, 6_000_000],
            [5_000_000, 6_000_000],
        ];
        add_zone(
            &mut s,
            top,
            &target,
            &outline,
            &[],
            Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
        );
        let params = json!({"min_connection_width_nm":150_000});
        let report = check(&s, params.clone());
        assert!(findings(&report, "connection_width").is_empty(), "stub_end_x={stub_end_x}: {report:#}");
        let mut job = s.design_check_job(&params).unwrap();
        while !job.step(1) {}
        assert_eq!(serde_json::to_value(job.take_report().unwrap()).unwrap(), report);
    }
}

/// Near-limit bridges anchored by circular vias (including a 1 nm shortfall) report one
/// `connection_width` finding in both hosts and stay quiet at exact equality.
#[test]
fn near_limit_track_between_limit_width_vias_flags_connection_width() {
    for bridge_width in [149_000_i64, 149_999_i64] {
        let (mut s, _target) = board_with_net();
        let top = copper_layers(&s)[0];
        for x in [5 * MM, 7 * MM] {
            s.apply(ADD_VIA, &json!({"at":{"x_nm":x,"y_nm":5 * MM},"via_diameter_nm":150_000,"via_drill_nm":50_000,"expected_revision":s.revision()}))
                .unwrap();
        }
        s.apply(
            ADD_TRACKS,
            &json!({
                "layer":top,
                "width_nm":bridge_width,
                "points":[{"x_nm":5 * MM,"y_nm":5 * MM},{"x_nm":7 * MM,"y_nm":5 * MM}],
                "expected_revision":s.revision()
            }),
        )
        .unwrap();
        for (limit, count) in [(150_000, 1), (bridge_width, 0)] {
            let params = json!({"min_connection_width_nm":limit});
            let report = check(&s, params.clone());
            let found = findings(&report, "connection_width");
            assert_eq!(found.len(), count, "bridge_width={bridge_width}, limit={limit}: {report:#}");
            if let Some(v) = found.first() {
                assert_eq!(v["at"], json!({"x_nm":6 * MM,"y_nm":5 * MM}));
            }
            let mut job = s.design_check_job(&params).unwrap();
            while !job.step(1) {}
            assert_eq!(serde_json::to_value(job.take_report().unwrap()).unwrap(), report);
        }
    }
}

/// Near-limit bridges anchored by 45-degree legal-width tracks or beveled/stepped pours report
/// one `connection_width` finding in both hosts and stay quiet at exact equality.
#[test]
fn near_limit_bridge_with_angled_and_beveled_stepped_shoulders() {
    // (a) Two 150000 nm 45-degree tracks joined by a 149000 nm horizontal track.
    {
        let (mut s, _target) = board_with_net();
        let top = copper_layers(&s)[0];
        for pts in [
            [Point { x_nm: 4 * MM, y_nm: 4 * MM }, Point { x_nm: 5 * MM, y_nm: 5 * MM }],
            [Point { x_nm: 7 * MM, y_nm: 5 * MM }, Point { x_nm: 8 * MM, y_nm: 6 * MM }],
        ] {
            s.apply(ADD_TRACKS, &json!({"layer":top,"width_nm":150_000,"points":pts,"expected_revision":s.revision()})).unwrap();
        }
        s.apply(
            ADD_TRACKS,
            &json!({
                "layer":top,
                "width_nm":149_000,
                "points":[{"x_nm":5 * MM,"y_nm":5 * MM},{"x_nm":7 * MM,"y_nm":5 * MM}],
                "expected_revision":s.revision()
            }),
        )
        .unwrap();
        for (limit, count) in [(150_000, 1), (149_000, 0)] {
            let params = json!({"min_connection_width_nm":limit});
            let report = check(&s, params.clone());
            let found = findings(&report, "connection_width");
            assert_eq!(found.len(), count, "45-deg limit={limit}: {report:#}");
            if let Some(v) = found.first() {
                assert_eq!(v["message"], "Copper connection width 0.149 mm on Top is below the 0.150 mm rule");
            }
            let mut job = s.design_check_job(&params).unwrap();
            while !job.step(1) {}
            assert_eq!(serde_json::to_value(job.take_report().unwrap()).unwrap(), report);
        }
    }

    // (b) Beveled/tapered 150000 nm pour and stepped 149500 nm shelf into a 149000 nm bridge.
    let outlines = [
        // 100 um beveled taper on both ends.
        vec![
            [5_000_000, 5_000_000],
            [6_000_000, 5_000_000],
            [6_100_000, 5_000_500],
            [7_000_000, 5_000_500],
            [7_100_000, 5_000_000],
            [8_100_000, 5_000_000],
            [8_100_000, 5_150_000],
            [7_100_000, 5_150_000],
            [7_000_000, 5_149_500],
            [6_100_000, 5_149_500],
            [6_000_000, 5_150_000],
            [5_000_000, 5_150_000],
        ],
        // 149500 nm shelf stepping into a 149000 nm bridge.
        vec![
            [5_000_000, 5_000_000],
            [6_000_000, 5_000_000],
            [6_000_000, 5_000_250],
            [6_200_000, 5_000_250],
            [6_200_000, 5_000_500],
            [7_200_000, 5_000_500],
            [7_200_000, 5_000_250],
            [7_400_000, 5_000_250],
            [7_400_000, 5_000_000],
            [8_400_000, 5_000_000],
            [8_400_000, 5_150_000],
            [7_400_000, 5_150_000],
            [7_400_000, 5_149_750],
            [7_200_000, 5_149_750],
            [7_200_000, 5_149_500],
            [6_200_000, 5_149_500],
            [6_200_000, 5_149_750],
            [6_000_000, 5_149_750],
            [6_000_000, 5_150_000],
            [5_000_000, 5_150_000],
        ],
    ];
    for outline in outlines {
        let (mut s, target) = board_with_net();
        let top = copper_layers(&s)[0];
        let id = add_zone(
            &mut s,
            top,
            &target,
            &outline,
            &[],
            Options { connection: Connection::Solid, min_island_area_nm2: 0, min_width_nm: 0, ..Options::default() },
        );
        for (limit, count) in [(150_000, 1), (149_000, 0)] {
            let params = json!({"min_connection_width_nm":limit});
            let report = check(&s, params.clone());
            let found = findings(&report, "connection_width");
            assert_eq!(found.len(), count, "{report:#}");
            if let Some(v) = found.first() {
                assert_eq!(v["items"], json!([id]));
                assert_eq!(v["message"], "Copper connection width 0.149 mm on Top is below the 0.150 mm rule");
            }
            let mut job = s.design_check_job(&params).unwrap();
            while !job.step(1) {}
            assert_eq!(serde_json::to_value(job.take_report().unwrap()).unwrap(), report);
        }
    }
}
