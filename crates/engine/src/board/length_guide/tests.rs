//! Geometry, authored-intent resolution, multi-constraint intersection, pose overrides,
//! explicit what-if limits, and read-only guarantees for `pcb.placement_length_guide`.

use super::{ESTIMATED_BASIS, GuideStatus, MAX_LIMITS, Metric, PLACEMENT_LENGTH_GUIDE, Pose, REPORT_VERSION, metric_distance_nm};
use crate::{
    CONNECT_PINS, CommandError, DELETE_WIRE, INITIALIZE_BOARD_SETUP, PLACE_RESISTOR, SET_FOOTPRINT_TRANSFORM, Session,
    board::{
        assignment::{ASSIGN_FOOTPRINT, PLACE_ASSIGNED_FOOTPRINT},
        power::resolve_net_membership,
        setup::Side,
        track::tests::view,
        update::INITIALIZE_BASELINE,
    },
    error_codes::ErrorCode,
    nets::{ClassTarget, NetAddress, State, intent},
    persistence::encode_documents,
    schematic::Point,
};
use serde_json::{Value, json};
use std::f64::consts::SQRT_2;

/// Two placed 0402 resistors joined by one two-pad net between R1 pad 2 and R2 pad 1.
/// Returns `(session, r1_fp_id, r2_fp_id, net_address)`.
fn two_resistors() -> (Session, String, String, NetAddress) {
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board": true})).unwrap();
    for index in 0..2 {
        session.apply(PLACE_RESISTOR, &json!({"x_nm": index * 10_000_000, "y_nm": 0, "expected_revision": session.revision()})).unwrap();
    }
    let symbols: Vec<_> = session.project().unwrap().symbols.iter().map(|s| (s.id(), s.component)).collect();
    let definition = crate::board::definition::basic_components("resistor-0402").unwrap();
    for (index, (_, component)) in symbols.iter().enumerate() {
        session
            .apply(
                ASSIGN_FOOTPRINT,
                &json!({
                    "component": format!("component-{component}"),
                    "library": definition.library,
                    "definition": definition.id,
                    "definition_revision": definition.revision,
                    "mapping": {"1": "1", "2": "2"},
                    "expected_revision": session.revision(),
                }),
            )
            .unwrap();
        session
            .apply(
                PLACE_ASSIGNED_FOOTPRINT,
                &json!({
                    "component": format!("component-{component}"),
                    "x_nm": index as i64 * 10_000_000,
                    "y_nm": 0,
                    "expected_revision": session.revision(),
                }),
            )
            .unwrap();
    }
    session
        .apply(
            CONNECT_PINS,
            &json!({
                "from": {"symbol": symbols[0].0, "terminal": "2"},
                "to": {"symbol": symbols[1].0, "terminal": "1"},
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    session
        .apply(INITIALIZE_BOARD_SETUP, &json!({"copper_layers": 2, "resolve_existing_footprints": true, "expected_revision": session.revision()}))
        .unwrap();
    session.apply(INITIALIZE_BASELINE, &json!({"expected_revision": session.revision()})).unwrap();

    let project = session.project().unwrap();
    let board_view = view(&session);
    let mut fps: Vec<_> = board_view.footprints().collect();
    fps.sort_by_key(|f| f.position.x_nm);
    let r1 = fps[0].id.clone();
    let r2 = fps[1].id.clone();
    let membership = fps[0].pads.iter().find(|p| p.number == "2").unwrap().net_membership.unwrap();
    let net = project
        .net_registry
        .records
        .iter()
        .filter(|r| matches!(r.state, State::Active {}))
        .find(|r| {
            let target = ClassTarget::Persistent { project: project.id(), scope: project.net_scope(), net: r.id };
            matches!(resolve_net_membership(project, board_view, &target), Ok((resolved, _)) if resolved == membership)
        })
        .expect("connected pads belong to an active net")
        .id;
    let address = NetAddress { project: project.id(), scope: project.net_scope(), net };
    (session, r1, r2, address)
}

/// Set authored electrical intent length limits on `net`.
fn set_max_length(session: &mut Session, net: NetAddress, max_length_nm: i64) {
    let target = json!({"kind": "net", "address": net});
    let args = json!({
        "version": intent::CONTRACT_VERSION,
        "expected_revision": session.revision(),
        "target": target,
        "intent": {"max_length_nm": max_length_nm},
    });
    session.apply(intent::SET, &args).unwrap();
}

/// Fixture: a part with one connection limited to 30 mm: the drawn area's edge lies 30 mm
/// (Manhattan or octilinear, as set) from the far pin (shifted by the near pad's local offset),
/// and moving the part outside it turns the indicator to fail.
#[test]
fn single_30mm_limit_edges_and_pass_fail_for_manhattan_and_octilinear() {
    let (mut session, r1, r2, net) = two_resistors();
    let limit_nm = 30_000_000_i64;
    set_max_length(&mut session, net, limit_nm);

    let board_view = view(&session);
    let fp1 = board_view.footprint(&r1).unwrap();
    let fp2 = board_view.footprint(&r2).unwrap();
    let far_pad = fp1.pads.iter().find(|p| p.number == "2").unwrap().center;
    let near_pad_cur = fp2.pads.iter().find(|p| p.number == "1").unwrap().center;
    let near_offset = Point { x_nm: near_pad_cur.x_nm - fp2.position.x_nm, y_nm: near_pad_cur.y_nm - fp2.position.y_nm };
    let expected_center = Point { x_nm: far_pad.x_nm - near_offset.x_nm, y_nm: far_pad.y_nm - near_offset.y_nm };

    // Manhattan: 4 vertices forming a diamond at exact L1 distance 30 mm from far_pad.
    let manhattan = board_view.placement_length_guide(&r2, Metric::Manhattan, None).unwrap();
    assert_eq!(manhattan.version, REPORT_VERSION);
    assert_eq!(manhattan.basis, ESTIMATED_BASIS);
    assert_eq!(manhattan.status, GuideStatus::Pass);
    assert!(manhattan.pass);
    let poly = manhattan.region.as_ref().expect("feasible Manhattan diamond");
    assert_eq!(poly.len(), 4);
    for &vertex in poly {
        let near_at_vertex = Point { x_nm: vertex.x_nm + near_offset.x_nm, y_nm: vertex.y_nm + near_offset.y_nm };
        assert_eq!(metric_distance_nm(near_at_vertex, far_pad, Metric::Manhattan), limit_nm);
    }
    assert!(poly.contains(&Point { x_nm: expected_center.x_nm + limit_nm, y_nm: expected_center.y_nm }));
    assert!(poly.contains(&Point { x_nm: expected_center.x_nm - limit_nm, y_nm: expected_center.y_nm }));
    assert!(poly.contains(&Point { x_nm: expected_center.x_nm, y_nm: expected_center.y_nm + limit_nm }));
    assert!(poly.contains(&Point { x_nm: expected_center.x_nm, y_nm: expected_center.y_nm - limit_nm }));

    // Moving R2 just inside (29 mm) passes; on the edge (30 mm) passes; outside (31 mm) fails.
    let inside = Pose::from_placement(Point { x_nm: expected_center.x_nm + 29_000_000, y_nm: expected_center.y_nm }, 0, false);
    let on_edge = Pose::from_placement(Point { x_nm: expected_center.x_nm + 30_000_000, y_nm: expected_center.y_nm }, 0, false);
    let outside = Pose::from_placement(Point { x_nm: expected_center.x_nm + 31_000_000, y_nm: expected_center.y_nm }, 0, false);
    assert_eq!(board_view.placement_length_guide(&r2, Metric::Manhattan, Some(inside)).unwrap().status, GuideStatus::Pass);
    let edge_report = board_view.placement_length_guide(&r2, Metric::Manhattan, Some(on_edge)).unwrap();
    assert_eq!((edge_report.status, edge_report.pass, edge_report.min_margin_nm), (GuideStatus::Pass, true, Some(0)));
    let fail_report = board_view.placement_length_guide(&r2, Metric::Manhattan, Some(outside)).unwrap();
    assert_eq!((fail_report.status, fail_report.pass, fail_report.min_margin_nm), (GuideStatus::Fail, false, Some(-1_000_000)));

    // Octilinear: 8 vertices forming a regular octagon at octilinear distance 30 mm from far_pad.
    let octi = board_view.placement_length_guide(&r2, Metric::Octilinear, None).unwrap();
    assert_eq!(octi.status, GuideStatus::Pass);
    let octi_poly = octi.region.as_ref().expect("feasible octilinear octagon");
    assert_eq!(octi_poly.len(), 8);
    for &vertex in octi_poly {
        let near_at_vertex = Point { x_nm: vertex.x_nm + near_offset.x_nm, y_nm: vertex.y_nm + near_offset.y_nm };
        let dist = metric_distance_nm(near_at_vertex, far_pad, Metric::Octilinear);
        assert!((dist - limit_nm).abs() <= 1, "expected 30 mm vertex distance, got {dist}");
    }
    // A diagonal point at (18 mm, 18 mm) has Manhattan distance 36 mm (FAIL) but octilinear
    // distance 18 * sqrt(2) = 25.456 mm (PASS).
    let diag_pose = Pose::from_placement(Point { x_nm: expected_center.x_nm + 18_000_000, y_nm: expected_center.y_nm + 18_000_000 }, 0, false);
    let diag_manhattan = board_view.placement_length_guide(&r2, Metric::Manhattan, Some(diag_pose)).unwrap();
    let diag_octilinear = board_view.placement_length_guide(&r2, Metric::Octilinear, Some(diag_pose)).unwrap();
    assert_eq!(diag_manhattan.status, GuideStatus::Fail);
    assert_eq!(diag_octilinear.status, GuideStatus::Pass);
    let expected_octi = (18_000_000.0 * SQRT_2).ceil() as i64;
    assert_eq!(diag_octilinear.limits[0].estimated_length_nm, expected_octi);

    // Moving diagonally outside the octilinear boundary (22 mm, 22 mm -> 31.11 mm) fails.
    let diag_out = Pose::from_placement(Point { x_nm: expected_center.x_nm + 22_000_000, y_nm: expected_center.y_nm + 22_000_000 }, 0, false);
    let diag_out_report = board_view.placement_length_guide(&r2, Metric::Octilinear, Some(diag_out)).unwrap();
    assert_eq!(diag_out_report.status, GuideStatus::Fail);
    assert!(!diag_out_report.pass);
}

/// Rotating by 90 degrees or flipping to the back side shifts the near pad's local offset and
/// moves the feasible region center accordingly.
#[test]
fn rotation_and_bottom_side_shift_feasible_region() {
    let (mut session, r1, r2, net) = two_resistors();
    let limit_nm = 20_000_000_i64;
    set_max_length(&mut session, net, limit_nm);

    let board_view = view(&session);
    let far_pad = board_view.footprint(&r1).unwrap().pads.iter().find(|p| p.number == "2").unwrap().center;
    let fp2 = board_view.footprint(&r2).unwrap();
    let near_pad_0 = fp2.pads.iter().find(|p| p.number == "1").unwrap().center;
    let dx0 = near_pad_0.x_nm - fp2.position.x_nm;
    assert_ne!(dx0, 0, "0402 pad 1 is offset from footprint origin");

    // Flipping to the back side mirrors local X, so origin at far_pad - (-dx0, 0) puts pad 1 on far_pad.
    let back_pose = Pose { at: Point { x_nm: far_pad.x_nm + dx0, y_nm: far_pad.y_nm }, rotation: 0, side: Side::Back };
    let back_report = board_view.placement_length_guide(&r2, Metric::Manhattan, Some(back_pose)).unwrap();
    assert_eq!(back_report.limits[0].near_position, far_pad);
    assert_eq!(back_report.limits[0].estimated_length_nm, 0);
    assert_eq!(back_report.min_margin_nm, Some(limit_nm));

    // Rotating 90 degrees turns (dx0, 0) to (0, -dx0) (board::rotate).
    let rot_pose = Pose { at: Point { x_nm: far_pad.x_nm, y_nm: far_pad.y_nm + dx0 }, rotation: 90, side: Side::Front };
    let rot_report = board_view.placement_length_guide(&r2, Metric::Manhattan, Some(rot_pose)).unwrap();
    assert_eq!(rot_report.limits[0].near_position, far_pad);
    assert_eq!(rot_report.limits[0].estimated_length_nm, 0);
}

/// Multiple length limits intersect into a smaller convex polygon; contradictory limits yield
/// `status: "unreachable"` with `region: null` and `pass: false`.
#[test]
fn multiple_limits_intersect_and_contradictory_limits_are_unreachable() {
    let (mut session, r1, r2, _) = two_resistors();
    let rev_before = session.revision();
    let bytes_before = encode_documents(session.snapshot().unwrap()).unwrap();

    // Two explicit limits from R2 pad 1 to R1 pad 1 and R1 pad 2 with overlapping 10 mm radii.
    let ok = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({
                "footprint": r2,
                "metric": "manhattan",
                "pose": {"at": {"x_nm": 0, "y_nm": 0}},
                "limits": [
                    {"near_pad": "1", "far": {"footprint": r1, "pad": "1"}, "max_length_nm": 10_000_000},
                    {"near_pad": "1", "far": {"footprint": r1, "pad": "2"}, "max_length_nm": 10_000_000},
                ],
            }),
        )
        .unwrap();
    let guide = &ok["placement_length_guide"];
    assert_eq!(guide["status"], "pass");
    assert_eq!(guide["pass"], true);
    let vertices = guide["region"].as_array().expect("non-empty intersection polygon");
    assert!(vertices.len() >= 4, "expected convex intersection polygon, got {vertices:?}");
    assert_eq!(guide["limits"].as_array().unwrap().len(), 2);

    // Contradictory limits: R1 pad 1 and pad 2 are ~1 mm apart; requiring both <= 100 um is impossible.
    let unreachable = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({
                "footprint": r2,
                "metric": "octilinear",
                "limits": [
                    {"near_pad": "1", "far": {"footprint": r1, "pad": "1"}, "max_length_nm": 100_000},
                    {"near_pad": "1", "far": {"footprint": r1, "pad": "2"}, "max_length_nm": 100_000},
                ],
            }),
        )
        .unwrap();
    let u = &unreachable["placement_length_guide"];
    assert_eq!(u["status"], "unreachable");
    assert_eq!(u["pass"], false);
    assert!(u["region"].is_null());
    assert!(u["reason"].as_str().is_some());

    // Read-only guarantee: revision and persisted bytes are untouched.
    assert_eq!(session.revision(), rev_before);
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), bytes_before);
}

/// Without authored max_length_nm, the command returns `no_limits` with `region: null`.
#[test]
fn footprint_without_limits_reports_no_limits() {
    let (mut session, _, r2, _) = two_resistors();
    let result = session.execute(PLACEMENT_LENGTH_GUIDE, &json!({"footprint": r2})).unwrap();
    let guide = &result["placement_length_guide"];
    assert_eq!(guide["status"], "no_limits");
    assert_eq!(guide["pass"], true);
    assert!(guide["region"].is_null());
    assert!(guide["limits"].as_array().unwrap().is_empty());
}

/// Invalid footprints, self-referencing far pads, unknown pads, and oversized limit arrays are refused.
#[test]
fn refusals_for_invalid_inputs() {
    let (mut session, r1, r2, _) = two_resistors();

    let unknown_fp = session.execute(PLACEMENT_LENGTH_GUIDE, &json!({"footprint": "footprint-999"})).unwrap_err();
    assert_eq!(unknown_fp.code(), ErrorCode::NotFound);

    let self_far = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({
                "footprint": r2,
                "limits": [{"near_pad": "1", "far": {"footprint": r2, "pad": "2"}, "max_length_nm": 10_000_000}],
            }),
        )
        .unwrap_err();
    assert_eq!(self_far.code(), ErrorCode::InvalidParams);

    let bad_pad = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({
                "footprint": r2,
                "limits": [{"near_pad": "9", "far": {"footprint": r1, "pad": "1"}, "max_length_nm": 10_000_000}],
            }),
        )
        .unwrap_err();
    assert_eq!(bad_pad.code(), ErrorCode::NotFound);

    let too_many: Vec<Value> =
        (0..=MAX_LIMITS).map(|_| json!({"near_pad": "1", "far": {"footprint": r1, "pad": "1"}, "max_length_nm": 10_000_000})).collect();
    let over_cap: CommandError = session.execute(PLACEMENT_LENGTH_GUIDE, &json!({"footprint": r2, "limits": too_many})).unwrap_err();
    assert_eq!(over_cap.code(), ErrorCode::InvalidParams);
}

/// Place `count` 0402 resistors in a row, returning `(session, symbol_ids, footprint_ids)`.
fn n_resistors(count: usize) -> (Session, Vec<String>, Vec<String>) {
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board": true})).unwrap();
    for index in 0..count {
        let row = (index / 4) as i64;
        let col = (index % 4) as i64;
        session.apply(PLACE_RESISTOR, &json!({"x_nm": col * 25_400_000, "y_nm": row * 25_400_000, "expected_revision": session.revision()})).unwrap();
    }
    let symbols: Vec<_> = session.project().unwrap().symbols.iter().map(|s| (s.id(), s.component)).collect();
    let definition = crate::board::definition::basic_components("resistor-0402").unwrap();
    for (index, (_, component)) in symbols.iter().enumerate() {
        session
            .apply(
                ASSIGN_FOOTPRINT,
                &json!({
                    "component": format!("component-{component}"),
                    "library": definition.library,
                    "definition": definition.id,
                    "definition_revision": definition.revision,
                    "mapping": {"1": "1", "2": "2"},
                    "expected_revision": session.revision(),
                }),
            )
            .unwrap();
        session
            .apply(
                PLACE_ASSIGNED_FOOTPRINT,
                &json!({
                    "component": format!("component-{component}"),
                    "x_nm": index as i64 * 10_000_000,
                    "y_nm": 0,
                    "expected_revision": session.revision(),
                }),
            )
            .unwrap();
    }
    let symbol_ids = symbols.into_iter().map(|(id, _)| id).collect();
    let mut fps: Vec<_> = view(&session).footprints().collect();
    fps.sort_by_key(|f| f.position.x_nm);
    let fp_ids = fps.into_iter().map(|f| f.id).collect();
    (session, symbol_ids, fp_ids)
}

/// F1 regression: splitting a baselined four-terminal net with an active maximum leaves the board
/// update pending. Both pending-only and pending-plus-passing-maximum must report `unavailable`
/// with `pass: false`, a reason, and no partial region, while unrelated footprints and explicit
/// `limits` overrides remain unaffected.
#[test]
fn pending_board_update_reports_unavailable_without_hiding_active_maximum() {
    let (mut session, syms, fps) = n_resistors(6);
    // Four-terminal chain on pin 1 of R1..R4; R5 and R6 start unconnected.
    for pair in [[0, 1], [1, 2], [2, 3]] {
        session
            .apply(
                CONNECT_PINS,
                &json!({
                    "from": {"symbol": syms[pair[0]], "terminal": "1"},
                    "to": {"symbol": syms[pair[1]], "terminal": "1"},
                    "expected_revision": session.revision(),
                }),
            )
            .unwrap();
    }
    let middle_wire = session.project().unwrap().wires()[1].id();
    // Second independent two-pad net between R2 pin 2 and R5 pin 1, plus an unrelated pair on R5/R6?
    // Keep R6 completely unrelated; connect R2 pin 2 to R5 pin 1 for the passing second net.
    session
        .apply(
            CONNECT_PINS,
            &json!({
                "from": {"symbol": syms[1], "terminal": "2"},
                "to": {"symbol": syms[4], "terminal": "1"},
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    session
        .apply(INITIALIZE_BOARD_SETUP, &json!({"copper_layers": 2, "resolve_existing_footprints": true, "expected_revision": session.revision()}))
        .unwrap();
    session.apply(INITIALIZE_BASELINE, &json!({"expected_revision": session.revision()})).unwrap();

    // Promote the four-terminal net via R1 pin 1 so the UUID stays on the {R1, R2} branch after split.
    session.apply(crate::nets::PROMOTE, &json!({"anchor": {"symbol": syms[0], "terminal": "1"}, "expected_revision": session.revision()})).unwrap();
    let pending_net = {
        let project = session.project().unwrap();
        let board_view = view(&session);
        let membership = board_view.footprint(&fps[0]).unwrap().pads.iter().find(|p| p.number == "1").unwrap().net_membership.unwrap();
        let id = project
            .net_registry
            .records
            .iter()
            .filter(|r| matches!(r.state, State::Active {}))
            .find(|r| {
                let target = ClassTarget::Persistent { project: project.id(), scope: project.net_scope(), net: r.id };
                matches!(resolve_net_membership(project, board_view, &target), Ok((resolved, _)) if resolved == membership)
            })
            .expect("four-terminal net is active")
            .id;
        NetAddress { project: project.id(), scope: project.net_scope(), net: id }
    };
    set_max_length(&mut session, pending_net, 30_000_000);

    // Promote the second net (R2 pin 2 <-> R5 pin 1) and keep it mapped; author its limit after checking pending-only.
    session.apply(crate::nets::PROMOTE, &json!({"anchor": {"symbol": syms[4], "terminal": "1"}, "expected_revision": session.revision()})).unwrap();
    let second_net = {
        let project = session.project().unwrap();
        let board_view = view(&session);
        let membership = board_view.footprint(&fps[4]).unwrap().pads.iter().find(|p| p.number == "1").unwrap().net_membership.unwrap();
        let id = project
            .net_registry
            .records
            .iter()
            .filter(|r| matches!(r.state, State::Active {}))
            .find(|r| {
                let target = ClassTarget::Persistent { project: project.id(), scope: project.net_scope(), net: r.id };
                matches!(resolve_net_membership(project, board_view, &target), Ok((resolved, _)) if resolved == membership)
            })
            .expect("second net is active")
            .id;
        NetAddress { project: project.id(), scope: project.net_scope(), net: id }
    };

    // Split the four-terminal net into {R1, R2} (UUID-retaining, Active) and {R3, R4}, leaving the board update pending.
    session.apply(DELETE_WIRE, &json!({"wire": middle_wire, "expected_revision": session.revision()})).unwrap();
    assert!(matches!(session.project().unwrap().net_registry.record(pending_net.net).unwrap().state, State::Active {}));

    // 1. Pending-only on R2: must NOT report no_limits / pass=true.
    let pending_only = session.execute(PLACEMENT_LENGTH_GUIDE, &json!({"footprint": fps[1]})).unwrap();
    let g1 = &pending_only["placement_length_guide"];
    assert_eq!(g1["status"], "unavailable");
    assert_eq!(g1["pass"], false);
    assert!(g1["region"].is_null());
    assert!(g1["min_margin_nm"].is_null());
    assert!(g1["limits"].as_array().unwrap().is_empty());
    assert!(g1["reason"].as_str().is_some_and(|r| r.contains("pending")), "expected pending reason, got {g1}");

    // 2. Pending plus another passing mapped maximum on R2: still unavailable, no partial region.
    set_max_length(&mut session, second_net, 100_000_000);
    let pending_plus_passing = session.execute(PLACEMENT_LENGTH_GUIDE, &json!({"footprint": fps[1]})).unwrap();
    let g2 = &pending_plus_passing["placement_length_guide"];
    assert_eq!(g2["status"], "unavailable");
    assert_eq!(g2["pass"], false);
    assert!(g2["region"].is_null());
    assert!(g2["min_margin_nm"].is_null());
    assert!(g2["limits"].as_array().unwrap().is_empty());
    assert!(g2["reason"].as_str().is_some_and(|r| r.contains("pending")), "expected pending reason, got {g2}");

    // 3. Unrelated target R5 (only on second_net) still passes; unrelated R6 still reports no_limits.
    let r5_report = view(&session).placement_length_guide(&fps[4], Metric::Manhattan, None).unwrap();
    assert_eq!(r5_report.status, GuideStatus::Pass);
    assert!(r5_report.pass && r5_report.region.is_some());
    let r6_report = view(&session).placement_length_guide(&fps[5], Metric::Manhattan, None).unwrap();
    assert_eq!(r6_report.status, GuideStatus::NoLimits);
    assert!(r6_report.pass);

    // 4. Explicit what-if limits override on R2 is NOT blocked by the pending authored net.
    let explicit = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({
                "footprint": fps[1],
                "limits": [{"near_pad": "2", "far": {"footprint": fps[4], "pad": "1"}, "max_length_nm": 100_000_000}],
            }),
        )
        .unwrap();
    assert_eq!(explicit["placement_length_guide"]["status"], "pass");
    assert_eq!(explicit["placement_length_guide"]["pass"], true);
}

/// F2 regression: octilinear feasibility and region must be invariant to `pose.at` translation
/// and share one boundary policy with distance evaluation.
#[test]
fn octilinear_feasibility_is_translation_invariant_and_preserves_30mm_equality() {
    let (mut session, _, fps) = n_resistors(3);
    // Position R1 and R3 so R1 pad 2 and R3 pad 2 are separated by exactly (60_000_000, 2) nm.
    // Both footprints share rotation 0 and side front, so pad 2 has identical local offset on both.
    session
        .apply(SET_FOOTPRINT_TRANSFORM, &json!({"footprint": fps[0], "x_nm": 0, "y_nm": 0, "rotation": 0, "expected_revision": session.revision()}))
        .unwrap();
    session
        .apply(
            SET_FOOTPRINT_TRANSFORM,
            &json!({"footprint": fps[2], "x_nm": 60_000_000, "y_nm": 2, "rotation": 0, "expected_revision": session.revision()}),
        )
        .unwrap();

    let board_view = view(&session);
    let far_a = board_view.footprint(&fps[0]).unwrap().pads.iter().find(|p| p.number == "2").unwrap().center;
    let far_b = board_view.footprint(&fps[2]).unwrap().pads.iter().find(|p| p.number == "2").unwrap().center;
    assert_eq!((far_b.x_nm - far_a.x_nm, far_b.y_nm - far_a.y_nm), (60_000_000, 2));

    let fp_target = board_view.footprint(&fps[1]).unwrap();
    let near_pad_cur = fp_target.pads.iter().find(|p| p.number == "1").unwrap().center;
    let near_offset = Point { x_nm: near_pad_cur.x_nm - fp_target.position.x_nm, y_nm: near_pad_cur.y_nm - fp_target.position.y_nm };
    let first_center = Point { x_nm: far_a.x_nm - near_offset.x_nm, y_nm: far_a.y_nm - near_offset.y_nm };
    let midpoint = Point { x_nm: first_center.x_nm + 30_000_000, y_nm: first_center.y_nm + 1 };

    let limits = json!([
        {"near_pad": "1", "far": {"footprint": fps[0], "pad": "2"}, "max_length_nm": 30_000_000},
        {"near_pad": "1", "far": {"footprint": fps[2], "pad": "2"}, "max_length_nm": 30_000_000},
    ]);
    let at_first = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({"footprint": fps[1], "metric": "octilinear", "pose": {"at": first_center, "rotation": 0, "side": "front"}, "limits": limits}),
        )
        .unwrap();
    let at_mid = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({"footprint": fps[1], "metric": "octilinear", "pose": {"at": midpoint, "rotation": 0, "side": "front"}, "limits": limits}),
        )
        .unwrap();

    let g_first = &at_first["placement_length_guide"];
    let g_mid = &at_mid["placement_length_guide"];
    assert_eq!(g_first["status"], "unreachable");
    assert_eq!(g_mid["status"], "unreachable");
    assert_eq!(g_first["region"], g_mid["region"]);
    assert!(g_mid["region"].is_null());
    assert_eq!(g_mid["pass"], false);
    // At the midpoint, each exact octilinear distance is 30_000_000 + (sqrt(2) - 1) > 30_000_000,
    // so both limits must fail with estimated_length_nm = 30_000_001 and margin -1.
    for row in g_mid["limits"].as_array().unwrap() {
        assert_eq!(row["estimated_length_nm"], 30_000_001);
        assert_eq!(row["margin_nm"], -1);
        assert_eq!(row["pass"], false);
    }

    // Ordinary 30 mm equality remains feasible and passes at the exact midpoint (60_000_000, 0) apart.
    session
        .apply(
            SET_FOOTPRINT_TRANSFORM,
            &json!({"footprint": fps[2], "x_nm": 60_000_000, "y_nm": 0, "rotation": 0, "expected_revision": session.revision()}),
        )
        .unwrap();
    let exact_mid = Point { x_nm: first_center.x_nm + 30_000_000, y_nm: first_center.y_nm };
    let eq_first = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({"footprint": fps[1], "metric": "octilinear", "pose": {"at": first_center, "rotation": 0, "side": "front"}, "limits": limits}),
        )
        .unwrap();
    let eq_mid = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({"footprint": fps[1], "metric": "octilinear", "pose": {"at": exact_mid, "rotation": 0, "side": "front"}, "limits": limits}),
        )
        .unwrap();
    let gf = &eq_first["placement_length_guide"];
    let gm = &eq_mid["placement_length_guide"];
    assert_eq!(gf["status"], "fail");
    assert_eq!(gm["status"], "pass");
    assert_eq!(gm["min_margin_nm"], 0);
    assert_eq!(gf["region"], gm["region"]);
    assert_eq!(gm["region"], json!([exact_mid]));
}

/// Exact lattice feasibility: when continuous balls intersect only at fractional coordinates
/// (no integer nanometre pose satisfies all limits), both Manhattan and octilinear report
/// `unreachable` (`None`), while thin feasible strips with integer solutions stay reachable.
#[test]
fn integer_lattice_feasibility_matches_exact_metric_distance() {
    use super::{intersect_manhattan, intersect_octilinear};

    // Four L=1 balls at the corners of a 1 nm unit square intersect continuously at (0.5, 0.5)
    // but contain no integer lattice point under either metric.
    let unit_square = [(0_i128, 0_i128, 1_i128), (1, 0, 1), (0, 1, 1), (1, 1, 1)];
    assert!(intersect_manhattan(0, 0, &unit_square).is_none());
    assert!(intersect_octilinear(0, 0, &unit_square).is_none());

    // Exact octilinear F2 separation (60_000_000, 2) with L = 30_000_000 has empty intersection;
    // (60_000_000, 0) intersects at the single exact midpoint (30_000_000, 0).
    assert!(intersect_octilinear(0, 0, &[(0, 0, 30_000_000), (60_000_000, 2, 30_000_000)]).is_none());
    assert_eq!(intersect_octilinear(0, 0, &[(0, 0, 30_000_000), (60_000_000, 0, 30_000_000)]), Some(vec![Point { x_nm: 30_000_000, y_nm: 0 }]));

    // Narrow parallel octilinear strip (width 2*30 - (55 + 12*k) = 5 - 12*(sqrt(2)-1) ~ 0.0294 nm)
    // trimmed by a small ball: compare solver against exhaustive integer search on its bounding box.
    let strip_empty = [(0_i128, 0_i128, 30_i128), (55, 12, 30), (27, 6, 4)];
    let any_feasible = (20..=35_i64).any(|x| {
        (0..=15_i64).any(|y| {
            let p = Point { x_nm: x, y_nm: y };
            strip_empty.iter().all(|&(cx, cy, l)| metric_distance_nm(p, Point { x_nm: cx as i64, y_nm: cy as i64 }, Metric::Octilinear) <= l as i64)
        })
    });
    assert_eq!(intersect_octilinear(0, 0, &strip_empty).is_some(), any_feasible);

    // F1 four-limit 30 mm octilinear singleton: continuous vertices round to (-2, 4) and (-3, 8)
    // relative to (30_000_000, 0), neither of which passes; the solver must return the exact
    // integer witness (29_999_997, 7).
    let l = 30_000_000_i128;
    let f1_balls = [(0, 0, l), (2 * l - 8, 19, l), (l - 3, 8 - l, l), (l - 3, 4 + l, l)];
    assert_eq!(intersect_octilinear(0, 0, &f1_balls), Some(vec![Point { x_nm: 29_999_997, y_nm: 7 }]));

    // Degenerate Manhattan intersection with odd-sum continuous corners: only (-3, 0) and (-2, 0)
    // satisfy u in [-3, -2], v in [-3, -2]; every returned vertex must be feasible.
    let manh_odd = [(-5_i128, 0_i128, 3_i128), (0, 0, 3)];
    let manh_region = intersect_manhattan(0, 0, &manh_odd).expect("two integer Manhattan points");
    assert_eq!(manh_region, vec![Point { x_nm: -3, y_nm: 0 }, Point { x_nm: -2, y_nm: 0 }]);
    for p in &manh_region {
        for &(cx, cy, lim) in &manh_odd {
            assert!(metric_distance_nm(*p, Point { x_nm: cx as i64, y_nm: cy as i64 }, Metric::Manhattan) <= lim as i64);
        }
    }
}

/// F1 regression: when four 30 mm octilinear limits admit a single passing integer origin whose
/// continuous polygon vertices round to two failing endpoints, `pcb.placement_length_guide` must
/// return the exact singleton witness independent of `pose.at`, pass at the witness, and fail at
/// both rounded endpoints.
#[test]
fn octilinear_singleton_region_retains_exact_witness_and_rejects_rounded_endpoints() {
    let (mut session, _, fps) = n_resistors(5);
    let l = 30_000_000_i64;
    let shifts = [(0_i64, 0_i64), (2 * l - 8, 19), (l - 3, 8 - l), (l - 3, 4 + l)];
    for (idx, &(sx, sy)) in shifts.iter().enumerate() {
        session
            .apply(
                SET_FOOTPRINT_TRANSFORM,
                &json!({"footprint": fps[idx], "x_nm": sx, "y_nm": sy, "rotation": 0, "expected_revision": session.revision()}),
            )
            .unwrap();
    }

    let board_view = view(&session);
    let far_0 = board_view.footprint(&fps[0]).unwrap().pads.iter().find(|p| p.number == "2").unwrap().center;
    for (idx, &(sx, sy)) in shifts.iter().enumerate() {
        let far_i = board_view.footprint(&fps[idx]).unwrap().pads.iter().find(|p| p.number == "2").unwrap().center;
        assert_eq!((far_i.x_nm - far_0.x_nm, far_i.y_nm - far_0.y_nm), (sx, sy));
    }

    let fp_target = board_view.footprint(&fps[4]).unwrap();
    let near_pad_cur = fp_target.pads.iter().find(|p| p.number == "1").unwrap().center;
    let near_offset = Point { x_nm: near_pad_cur.x_nm - fp_target.position.x_nm, y_nm: near_pad_cur.y_nm - fp_target.position.y_nm };
    let first_center = Point { x_nm: far_0.x_nm - near_offset.x_nm, y_nm: far_0.y_nm - near_offset.y_nm };
    let witness = Point { x_nm: first_center.x_nm + l - 3, y_nm: first_center.y_nm + 7 };
    let rounded_lo = Point { x_nm: first_center.x_nm + l - 2, y_nm: first_center.y_nm + 4 };
    let rounded_hi = Point { x_nm: first_center.x_nm + l - 3, y_nm: first_center.y_nm + 8 };

    let limits = json!([
        {"near_pad": "1", "far": {"footprint": fps[0], "pad": "2"}, "max_length_nm": l},
        {"near_pad": "1", "far": {"footprint": fps[1], "pad": "2"}, "max_length_nm": l},
        {"near_pad": "1", "far": {"footprint": fps[2], "pad": "2"}, "max_length_nm": l},
        {"near_pad": "1", "far": {"footprint": fps[3], "pad": "2"}, "max_length_nm": l},
    ]);

    let at_witness = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({"footprint": fps[4], "metric": "octilinear", "pose": {"at": witness, "rotation": 0, "side": "front"}, "limits": limits}),
        )
        .unwrap();
    let at_lo = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({"footprint": fps[4], "metric": "octilinear", "pose": {"at": rounded_lo, "rotation": 0, "side": "front"}, "limits": limits}),
        )
        .unwrap();
    let at_hi = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({"footprint": fps[4], "metric": "octilinear", "pose": {"at": rounded_hi, "rotation": 0, "side": "front"}, "limits": limits}),
        )
        .unwrap();
    let at_origin = session
        .execute(
            PLACEMENT_LENGTH_GUIDE,
            &json!({"footprint": fps[4], "metric": "octilinear", "pose": {"at": first_center, "rotation": 0, "side": "front"}, "limits": limits}),
        )
        .unwrap();

    let gw = &at_witness["placement_length_guide"];
    assert_eq!(gw["status"], "pass");
    assert_eq!(gw["pass"], true);
    assert_eq!(gw["min_margin_nm"], 0);
    assert_eq!(gw["region"], json!([witness]));

    for (label, report) in [("rounded_lo", &at_lo), ("rounded_hi", &at_hi), ("origin", &at_origin)] {
        let g = &report["placement_length_guide"];
        assert_eq!(g["status"], "fail", "{label} must fail");
        assert_eq!(g["pass"], false, "{label} must fail");
        assert_eq!(g["region"], json!([witness]), "{label} must still report exact singleton witness");
    }
    assert_eq!(at_lo["placement_length_guide"]["min_margin_nm"], -1);
    assert_eq!(at_hi["placement_length_guide"]["min_margin_nm"], -1);
}
