use super::*;
use crate::{
    ADD_DRAWING, ADD_TRACKS, ADD_VIA, CHECK_DESIGN, INITIALIZE_BOARD_SETUP, Project, SET_RULES, SessionScope,
    board::{
        arc::{MAX_ARCS, SET_ARCS},
        rules::Values as Rules,
        setup::LayerPurpose,
        teardrop::{EDIT_TEARDROPS, Length, Parameters},
        track::tests::{copper_layers, routed_fixture, view},
    },
    edits::{CommittedEdit, EditObserver},
    persistence::{MAX_DOCUMENT_BYTES, decode_documents, decode_packed, encode_documents, encode_packed},
};
use std::sync::Mutex;

/// Synthetic two-layer board with a closed Board Outline built through shared commands.
/// Default rules keep 0.15 mm minimum width and 0.20 mm clearance, exceeding the 0.10 mm
/// external uncoated conductor spacing for 0-30 V in IPC-2221A clause 6.3, Table 6-1 (B2).
fn clean_board_fixture() -> (Session, Uuid) {
    let mut s = Session::default();
    s.apply("project.new", &json!({"create_board": true})).unwrap();
    s.apply(INITIALIZE_BOARD_SETUP, &json!({"copper_layers": 2, "expected_revision": s.revision()})).unwrap();
    let outline_layer = view(&s).layers().into_iter().find(|l| l.purpose == LayerPurpose::Outline).unwrap().id;
    let p = |x: i64, y: i64| json!({"x_nm": x, "y_nm": y});
    s.apply(
        ADD_DRAWING,
        &json!({
            "board": view(&s).target.board,
            "layer": outline_layer,
            "points": [p(-10_000_000, -10_000_000), p(20_000_000, -10_000_000), p(20_000_000, 20_000_000), p(-10_000_000, 20_000_000)],
            "closed": true,
            "expected_revision": s.revision(),
        }),
    )
    .unwrap();
    let front = copper_layers(&s)[0];
    (s, front)
}

fn assert_invalid_params(error: CommandError, reason: &str) {
    assert!(matches!(&error, CommandError::InvalidParams(_)), "{error:?}");
    assert!(error.to_string().contains(reason), "{error}");
}

fn assert_unavailable(error: CommandError, reason: &str) {
    assert!(matches!(&error, CommandError::Unavailable(_)), "{error:?}");
    assert!(error.to_string().contains(reason), "{error}");
}

/// Quarter arc at 5 mm: exact stored radius 5,000,000 nm, dry_run invariance, one undo step,
/// native folder/archive save/reopen, and clean DRC with the committed arc still present.
/// Uses 0.25 mm track width and default 0.20 mm clearance (above IPC-2221A clause 6.3 Table 6-1 B2
/// 0.10 mm uncoated external conductor spacing for 0-30 V).
#[test]
fn quarter_arc_5mm_exact_radius_dry_run_undo_reopen_and_drc_contract() {
    let (mut s, front) = clean_board_fixture();
    let board = view(&s).target.board;
    let pre_drc = s.execute(CHECK_DESIGN, &json!({"board": board})).unwrap();
    assert_eq!(pre_drc["design_check"]["total"], 0);

    let original = encode_documents(s.snapshot().unwrap()).unwrap();
    let revision = s.revision();
    let arc_id = Uuid::from_u128(0x7001);
    let mut request = json!({
        "board": board,
        "expected_revision": revision,
        "id": arc_id,
        "layer": front,
        "start": {"x_nm": 5_000_000, "y_nm": 0},
        "end": {"x_nm": 0, "y_nm": 5_000_000},
        "radius_nm": 5_000_000,
        "direction": "clockwise",
        "width_nm": 250_000,
        "dry_run": true,
    });

    let preview = s.execute(ROUTE_RADIUS_ARC, &request).unwrap();
    assert_eq!(preview["revision"], revision);
    assert_eq!(preview["radius_arc"]["dry_run"], true);
    assert_eq!(preview["radius_arc"]["changed"], true);
    assert_eq!(preview["radius_arc"]["requested_radius_nm"], 5_000_000);
    assert_eq!(preview["radius_arc"]["stored_radius_nm"], 5_000_000);
    assert_eq!(preview["radius_arc"]["stored_radius_squared_nm2"], "25000000000000");
    assert_eq!(preview["radius_arc"]["exact_center"], true);
    assert_eq!(preview["radius_arc"]["arc"]["center"], json!({"x_nm": 0, "y_nm": 0}));
    assert_eq!(preview["radius_arc"]["before"], json!([]));
    assert_eq!(preview["radius_arc"]["after"].as_array().unwrap().len(), 1);
    assert_eq!(s.revision(), revision);
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), original);

    request["dry_run"] = json!(false);
    let applied = s.execute(ROUTE_RADIUS_ARC, &request).unwrap();
    assert_eq!(s.revision(), revision + 1);
    assert_eq!(applied["radius_arc"]["arc"], preview["radius_arc"]["arc"]);
    assert_eq!(applied["radius_arc"]["after"], preview["radius_arc"]["after"]);
    let stored = view(&s).arc_tracks();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].center, Point { x_nm: 0, y_nm: 0 });
    assert_eq!(stored[0].radius_squared_nm2(), Ok(25_000_000_000_000));
    assert_eq!(stored[0].validate(), Ok(()));

    // Native folder and packed archive round-trips preserve the exact arc record byte-for-byte.
    let saved = encode_documents(s.snapshot().unwrap()).unwrap();
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(encode_documents(reopened.clone()).unwrap(), saved);
    assert_eq!(reopened.boards().next().unwrap().arc_tracks(), stored);
    let packed = encode_packed(reopened).unwrap();
    assert_eq!(encode_packed(decode_packed(&packed).unwrap().project).unwrap(), packed);

    let arc_drc = s.execute(CHECK_DESIGN, &json!({"board": board})).unwrap();
    assert_eq!(arc_drc["design_check"]["total"], 0, "{arc_drc}");
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), saved);

    // One undo step restores the exact prior bytes and a DRC-clean board; redo restores the arc.
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), original);
    let post_undo_drc = s.execute(CHECK_DESIGN, &json!({"board": board})).unwrap();
    assert_eq!(post_undo_drc["design_check"]["total"], 0);
    s.apply("edit.redo", &json!({})).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), saved);
}

/// Direction and major/minor flags uniquely select all four arcs between two anchors,
/// and semicircles (`chord == 2 * radius`) place the center at the exact midpoint.
#[test]
fn solve_selects_all_four_quarter_and_three_quarter_arcs_plus_semicircles() {
    let id = Uuid::from_u128(1);
    let layer = Uuid::from_u128(2);
    let start = Point { x_nm: 5_000_000, y_nm: 0 };
    let end = Point { x_nm: 0, y_nm: 5_000_000 };

    for (direction, major, expected_center) in [
        (Direction::Clockwise, false, Point { x_nm: 0, y_nm: 0 }),
        (Direction::Counterclockwise, false, Point { x_nm: 5_000_000, y_nm: 5_000_000 }),
        (Direction::Clockwise, true, Point { x_nm: 5_000_000, y_nm: 5_000_000 }),
        (Direction::Counterclockwise, true, Point { x_nm: 0, y_nm: 0 }),
    ] {
        let plan = solve(Request { id, layer, width_nm: 250_000, start, end, radius_nm: 5_000_000, direction, major }).unwrap();
        assert_eq!(plan.arc.center, expected_center);
        assert_eq!(plan.arc.direction, direction);
        assert!(plan.exact_center);
        assert_eq!(plan.stored_radius_nm(), 5_000_000);
        assert_eq!(plan.stored_radius_squared_nm2, 25_000_000_000_000);
    }

    for direction in [Direction::Clockwise, Direction::Counterclockwise] {
        for major in [false, true] {
            let plan = solve(Request {
                id,
                layer,
                width_nm: 250_000,
                start: Point { x_nm: 0, y_nm: 0 },
                end: Point { x_nm: 10_000_000, y_nm: 0 },
                radius_nm: 5_000_000,
                direction,
                major,
            })
            .unwrap();
            assert_eq!(plan.arc.center, Point { x_nm: 5_000_000, y_nm: 0 });
            assert_eq!(plan.arc.direction, direction);
            assert!(plan.exact_center);
            assert_eq!(plan.stored_radius_nm(), 5_000_000);
        }
    }
}

/// Irrational circle-circle intersections round the center to an integer lattice point
/// that satisfies `ArcTrack::validate`'s 1 nm endpoint rule, including odd-sum diagonal
/// semicircles where naive axis rounding would exceed 1 nm.
#[test]
fn solve_rounds_irrational_and_odd_midpoint_centers_within_one_nanometre() {
    let id = Uuid::from_u128(1);
    let layer = Uuid::from_u128(2);
    let cases = [
        // Horizontal chord 10 mm, radius 6 mm -> h = sqrt(11) mm (irrational).
        (Point { x_nm: 0, y_nm: 0 }, Point { x_nm: 10_000_000, y_nm: 0 }, 6_000_000),
        // Diagonal chord with irrational center on both axes.
        (Point { x_nm: 1_000_000, y_nm: 2_000_000 }, Point { x_nm: 7_000_000, y_nm: 5_000_000 }, 5_000_000),
        // Odd-sum diagonal near-semicircle where rounding both coordinates the same way breaks 1 nm.
        (Point { x_nm: 0, y_nm: 0 }, Point { x_nm: 1_000_001, y_nm: 1_000_001 }, 707_108),
        // Very small radius (1 nm) with unit chord.
        (Point { x_nm: 0, y_nm: 0 }, Point { x_nm: 1, y_nm: 0 }, 1),
    ];

    for (start, end, radius_nm) in cases {
        for direction in [Direction::Clockwise, Direction::Counterclockwise] {
            for major in [false, true] {
                let plan = solve(Request { id, layer, width_nm: 250_000, start, end, radius_nm, direction, major }).unwrap();
                assert_eq!(plan.arc.validate(), Ok(()));
                let stored = plan.stored_radius_nm();
                assert!((stored - radius_nm).abs() <= 1, "start={start:?} end={end:?} r={radius_nm} stored={stored}");
            }
        }
    }
}

/// Omitted `width_nm` adopts the board's preferred track width; an explicit width cannot weaken
/// the board's minimum track width.
#[test]
fn width_defaults_to_board_preference_and_respects_board_minimum() {
    let (mut s, front) = clean_board_fixture();
    let board = view(&s).target.board;
    let rules = Rules { min_track_width_nm: 300_000, preferred_track_width_nm: 450_000, ..Rules::default() };
    s.apply(SET_RULES, &json!({"board": board, "rules": rules, "expected_revision": s.revision()})).unwrap();

    let revision = s.revision();
    let too_narrow = json!({
        "board": board,
        "expected_revision": revision,
        "id": Uuid::from_u128(10),
        "layer": front,
        "start": {"x_nm": 5_000_000, "y_nm": 0},
        "end": {"x_nm": 0, "y_nm": 5_000_000},
        "radius_nm": 5_000_000,
        "direction": "clockwise",
        "width_nm": 250_000,
    });
    assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &too_narrow).unwrap_err(), "board minimum");
    assert_eq!(s.revision(), revision);

    let defaulted = json!({
        "board": board,
        "expected_revision": revision,
        "id": Uuid::from_u128(11),
        "layer": front,
        "start": {"x_nm": 5_000_000, "y_nm": 0},
        "end": {"x_nm": 0, "y_nm": 5_000_000},
        "radius_nm": 5_000_000,
        "direction": "clockwise",
    });
    let result = s.execute(ROUTE_RADIUS_ARC, &defaulted).unwrap();
    assert_eq!(result["radius_arc"]["arc"]["width_nm"], 450_000);
    assert_eq!(view(&s).arc_tracks()[0].width_nm, 450_000);
}

/// Infeasible radii, coincident anchors, out-of-bounds centers, duplicate copper IDs,
/// foreign/non-copper layers, stale revisions, missing board and non-integer JSON tokens
/// all fail without mutating the project or history.
#[test]
fn invalid_requests_refuse_without_changing_revision_or_bytes() {
    let description = crate::catalog().iter().find(|c| c.id == ROUTE_RADIUS_ARC).unwrap().to_json();
    assert_eq!(description["params"]["required"], json!(["board", "expected_revision", "id", "layer", "start", "end", "radius_nm", "direction"]));

    let (mut s, front) = clean_board_fixture();
    let board = view(&s).target.board;
    let outline_layer = view(&s).layers().into_iter().find(|l| l.purpose == LayerPurpose::Outline).unwrap().id;
    s.apply(
        ADD_TRACKS,
        &json!({"board": board, "layer": front, "width_nm": 250_000, "points": [{"x_nm": -8_000_000, "y_nm": 0}, {"x_nm": -6_000_000, "y_nm": 0}], "expected_revision": s.revision()}),
    )
    .unwrap();
    s.apply(ADD_VIA, &json!({"board": board, "at": {"x_nm": -8_000_000, "y_nm": 2_000_000}, "expected_revision": s.revision()})).unwrap();
    let existing_track_id = view(&s).tracks()[0].id;
    let existing_via_id = view(&s).vias()[0].id;
    let first_arc_id = Uuid::from_u128(0x7010);
    s.apply(
        ROUTE_RADIUS_ARC,
        &json!({
            "board": board,
            "expected_revision": s.revision(),
            "id": first_arc_id,
            "layer": front,
            "start": {"x_nm": 5_000_000, "y_nm": 0},
            "end": {"x_nm": 0, "y_nm": 5_000_000},
            "radius_nm": 5_000_000,
            "direction": "clockwise",
        }),
    )
    .unwrap();

    let revision = s.revision();
    let snapshot = s.snapshot().unwrap();
    let history = (s.undo.len(), s.redo.len());
    let before = encode_documents(snapshot.clone()).unwrap();
    let base = json!({
        "board": board,
        "expected_revision": revision,
        "id": Uuid::from_u128(0x7011),
        "layer": front,
        "start": {"x_nm": 5_000_000, "y_nm": 0},
        "end": {"x_nm": 0, "y_nm": 5_000_000},
        "radius_nm": 5_000_000,
        "direction": "counterclockwise",
    });

    // Infeasible radius (chord > 2 * radius).
    let mut small_r = base.clone();
    small_r["radius_nm"] = json!(1_000_000);
    assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &small_r).unwrap_err(), "smaller than half");

    // Coincident anchors.
    let mut same_ends = base.clone();
    same_ends["end"] = same_ends["start"].clone();
    assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &same_ends).unwrap_err(), "distinct");

    // Center out of board coordinate bounds.
    let mut oob_center = base.clone();
    oob_center["start"] = json!({"x_nm": MAX_CENTER_NM - 1000, "y_nm": 0});
    oob_center["end"] = json!({"x_nm": MAX_CENTER_NM - 1000, "y_nm": 2000});
    oob_center["radius_nm"] = json!(100_000_000);
    oob_center["direction"] = json!("counterclockwise");
    assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &oob_center).unwrap_err(), "outside the board coordinate range");

    // Duplicate IDs across arcs, straight tracks and vias.
    for dup in [first_arc_id, existing_track_id, existing_via_id] {
        let mut req = base.clone();
        req["id"] = json!(dup);
        assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &req).unwrap_err(), "duplicate arc");
    }

    // Non-copper layer.
    let mut bad_layer = base.clone();
    bad_layer["layer"] = json!(outline_layer);
    assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &bad_layer).unwrap_err(), "copper layer");

    // Missing board.
    let mut no_board = base.clone();
    no_board.as_object_mut().unwrap().remove("board");
    assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &no_board).unwrap_err(), "needs `board`");

    // Foreign board.
    let mut foreign = base.clone();
    foreign["board"] = json!(Uuid::from_u128(999));
    let err = s.execute(ROUTE_RADIUS_ARC, &foreign).unwrap_err();
    assert_eq!(err.code(), crate::error_codes::ErrorCode::NotFound);

    // Stale revision.
    let mut stale = base.clone();
    stale["expected_revision"] = json!(revision - 1);
    let err = s.execute(ROUTE_RADIUS_ARC, &stale).unwrap_err();
    assert_eq!(err.code(), crate::error_codes::ErrorCode::StaleRevision);

    // Nil UUIDs for id and layer.
    for field in ["id", "layer"] {
        let mut nil_req = base.clone();
        nil_req[field] = json!(Uuid::nil());
        assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &nil_req).unwrap_err(), "non-nil UUID");
    }

    // Non-integer JSON token spellings for radius_nm.
    for spelling in ["5000000.0", "5e6", "-0", "0"] {
        let mut malformed = base.clone();
        malformed["radius_nm"] = serde_json::from_str(spelling).unwrap();
        assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &malformed).unwrap_err(), "radius_nm");
    }

    assert_eq!(s.revision(), revision);
    assert!(Arc::ptr_eq(&snapshot, &s.snapshot().unwrap()));
    assert_eq!((s.undo.len(), s.redo.len()), history);
    assert_eq!(s.inspect()["can_undo"], true);
    assert_eq!(s.inspect()["can_redo"], false);
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
    s.apply("edit.undo", &json!({})).unwrap();
    assert!(view(&s).arc_tracks().is_empty());
    assert_eq!(s.inspect()["can_redo"], true);
}

/// Published command contracts and runtime validation both reject the nil UUID for `id` and
/// `layer`, and both accept ordinary non-nil UUIDs.
#[test]
fn schema_and_runtime_reject_nil_uuids_for_id_and_layer() {
    let described = crate::catalog().iter().find(|c| c.id == ROUTE_RADIUS_ARC).unwrap().to_json();
    let snapshot: Value = serde_json::from_str(include_str!("../../../../../../docs/schemas/command-contracts.json")).unwrap();
    let expected = crate::non_nil_uuid_schema();
    assert_eq!(expected["type"], "string");
    assert_eq!(expected["format"], "uuid");
    assert_eq!(expected["not"]["const"], Uuid::nil().to_string());

    for field in ["id", "layer"] {
        let mut catalog_schema = described["params"]["properties"][field].clone();
        catalog_schema.as_object_mut().unwrap().remove("description");
        let published_schema = &snapshot["commands"][ROUTE_RADIUS_ARC]["params"]["properties"][field];
        assert_eq!(catalog_schema, expected, "{field} catalog schema must require non-nil UUID");
        assert_eq!(published_schema, &expected, "{field} published schema must require non-nil UUID");
        let schema_accepts = |id: Uuid| {
            let text = id.to_string();
            Uuid::parse_str(&text).is_ok() && published_schema["not"]["const"].as_str() != Some(text.as_str())
        };
        assert!(!schema_accepts(Uuid::nil()), "{field} schema must reject nil UUID");
        assert!(schema_accepts(Uuid::from_u128(0x7050)), "{field} schema must accept ordinary UUID");
    }

    let (mut s, front) = clean_board_fixture();
    let board = view(&s).target.board;
    let revision = s.revision();
    let initial = s.snapshot().unwrap();
    let history = (s.undo.len(), s.redo.len());
    let before = encode_documents(initial.clone()).unwrap();
    let valid_id = Uuid::from_u128(0x7050);

    for dry_run in [true, false] {
        for (id, layer) in [(Uuid::nil(), front), (valid_id, Uuid::nil())] {
            let request = json!({
                "board": board,
                "expected_revision": revision,
                "id": id,
                "layer": layer,
                "start": {"x_nm": 5_000_000, "y_nm": 0},
                "end": {"x_nm": 0, "y_nm": 5_000_000},
                "radius_nm": 5_000_000,
                "direction": "clockwise",
                "dry_run": dry_run,
            });
            assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &request).unwrap_err(), "non-nil UUID");
        }
    }
    assert_eq!(s.revision(), revision);
    assert!(Arc::ptr_eq(&initial, &s.snapshot().unwrap()));
    assert_eq!((s.undo.len(), s.redo.len()), history);
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);

    let valid = json!({
        "board": board,
        "expected_revision": revision,
        "id": valid_id,
        "layer": front,
        "start": {"x_nm": 5_000_000, "y_nm": 0},
        "end": {"x_nm": 0, "y_nm": 5_000_000},
        "radius_nm": 5_000_000,
        "direction": "clockwise",
    });
    s.execute(ROUTE_RADIUS_ARC, &valid).unwrap();
    assert_eq!(view(&s).arc_tracks().len(), 1);
    assert_eq!(view(&s).arc_tracks()[0].id, valid_id);
}

/// An arc-bearing board with no straight tracks, vias, assignments, mapped footprints, or test
/// points still enforces the native 16 MiB board-document budget before preview or publish.
#[test]
fn arc_only_board_preflights_native_16_mib_document_limit() {
    let mut s = routed_fixture();
    let front = copper_layers(&s)[0];
    let mut project = s.project().unwrap().clone();
    let path = project.board_document_path().unwrap();
    {
        let board = Arc::make_mut(&mut project.board);
        board.assignments.clear();
        board.footprints.clear();
        board.reindex_footprints();
    }
    assert!(
        project.board.tracks.is_empty()
            && project.board.vias.is_empty()
            && project.board.arcs.is_empty()
            && project.board.assignments.is_empty()
            && project.board.footprints().iter().all(|f| f.mapping.is_none())
            && !project.board.has_test_points()
    );
    let board_id = project.board_target().unwrap().board;
    let bytes = encode_documents(Arc::new(project.clone())).unwrap()[&path].len();

    let baseline = Arc::make_mut(Arc::make_mut(&mut project.board).baseline.as_mut().unwrap());
    let nets: Vec<_> = baseline.nets.iter_mut().filter(|net| net.terminals.len() >= 2).take(2).collect();
    let mut nets: [&mut crate::board::update::NetState; 2] = nets.try_into().unwrap();
    let suffix = "🟦".repeat(185);
    let mut remaining = MAX_DOCUMENT_BYTES - bytes - 32;
    for i in 0.. {
        let net = &mut nets[i % 2];
        let name = format!("arc-budget-{i:05}-{suffix}");
        let framing = if net.names.is_empty() { 2 } else { 3 };
        if remaining < name.len() + framing {
            if remaining >= 4 {
                let len = remaining - framing - 1;
                net.names.push(format!("z{}{}", "🟦".repeat(len / 4), "x".repeat(len % 4)));
            }
            break;
        }
        remaining -= name.len() + framing;
        net.names.push(name);
    }

    let mut fits = project.clone();
    {
        let baseline = Arc::make_mut(Arc::make_mut(&mut fits.board).baseline.as_mut().unwrap());
        let mut dropped = 0usize;
        for net in baseline.nets.iter_mut().filter(|net| net.terminals.len() >= 2).take(2) {
            while dropped < 8 && !net.names.is_empty() {
                net.names.pop();
                dropped += 1;
            }
        }
    }

    let saved = encode_documents(Arc::new(project)).unwrap();
    assert!((32..36).contains(&(MAX_DOCUMENT_BYTES - saved[&path].len())));
    s.open_snapshot(decode_documents(&saved).unwrap());
    let snapshot = s.snapshot().unwrap();
    let revision = s.revision();
    let history = (s.undo.len(), s.redo.len());
    let log = Arc::new(RadiusLog::default());
    s.observe_edits(Some(log.clone()));

    let request = |rev, dry_run| {
        json!({
            "board": board_id,
            "expected_revision": rev,
            "id": Uuid::from_u128(0x7060),
            "layer": front,
            "start": {"x_nm": 5_000_000, "y_nm": 0},
            "end": {"x_nm": 0, "y_nm": 5_000_000},
            "radius_nm": 5_000_000,
            "direction": "clockwise",
            "dry_run": dry_run,
        })
    };

    for dry_run in [true, false] {
        assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &request(revision, dry_run)).unwrap_err(), "board document exceeds the 16 MiB limit");
    }
    assert!(Arc::ptr_eq(&snapshot, &s.snapshot().unwrap()));
    assert_eq!(s.revision(), revision);
    assert_eq!((s.undo.len(), s.redo.len()), history);
    assert!(log.0.lock().unwrap().is_empty());
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), saved);

    // Freeing enough headroom lets the exact same request preview, commit, and encode cleanly.
    let fits_saved = encode_documents(Arc::new(fits)).unwrap();
    s.open_snapshot(decode_documents(&fits_saved).unwrap());
    let rev = s.revision();
    s.execute(ROUTE_RADIUS_ARC, &request(rev, true)).unwrap();
    assert_eq!(s.revision(), rev);
    s.execute(ROUTE_RADIUS_ARC, &request(rev, false)).unwrap();
    assert_eq!(view(&s).arc_tracks().len(), 1);
    assert!(encode_documents(s.snapshot().unwrap()).unwrap()[&path].len() <= MAX_DOCUMENT_BYTES);
}

/// Attempting to route arc `MAX_ARCS + 1` (4,097th) through `pcb.route_radius_arc` refuses
/// atomically on both `dry_run` and apply without altering revision, snapshot, or undo history.
#[test]
fn max_arcs_overflow_refuses_dry_run_and_apply_atomically() {
    let (mut s, front) = clean_board_fixture();
    let board = view(&s).target.board;
    let arcs: Vec<ArcTrack> = (1..=MAX_ARCS)
        .map(|i| ArcTrack {
            id: Uuid::from_u128(i as u128),
            layer: front,
            width_nm: 250_000,
            center: Point { x_nm: 0, y_nm: 0 },
            start: Point { x_nm: 5_000_000, y_nm: 0 },
            end: Point { x_nm: 0, y_nm: 5_000_000 },
            direction: Direction::Clockwise,
        })
        .collect();
    s.apply(SET_ARCS, &json!({"board": board, "expected_revision": s.revision(), "arcs": arcs})).unwrap();
    assert_eq!(view(&s).arc_tracks().len(), MAX_ARCS);

    let snapshot = s.snapshot().unwrap();
    let revision = s.revision();
    let history = (s.undo.len(), s.redo.len());
    let before = encode_documents(snapshot.clone()).unwrap();

    for dry_run in [true, false] {
        let req = json!({
            "board": board,
            "expected_revision": revision,
            "id": Uuid::from_u128((MAX_ARCS + 1) as u128),
            "layer": front,
            "start": {"x_nm": 5_000_000, "y_nm": 0},
            "end": {"x_nm": 0, "y_nm": 5_000_000},
            "radius_nm": 5_000_000,
            "direction": "clockwise",
            "dry_run": dry_run,
        });
        assert_invalid_params(s.execute(ROUTE_RADIUS_ARC, &req).unwrap_err(), "at most 4096 circular arcs");
    }
    assert!(Arc::ptr_eq(&snapshot, &s.snapshot().unwrap()));
    assert_eq!(s.revision(), revision);
    assert_eq!((s.undo.len(), s.redo.len()), history);
    assert_eq!(s.inspect()["can_undo"], true);
    assert_eq!(s.inspect()["can_redo"], false);
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
}

/// Read-only sessions refuse `pcb.route_radius_arc` on both `dry_run` and apply through both
/// `execute` and `apply`, leaving revision, snapshot bytes and undo history untouched.
#[test]
fn read_only_session_refuses_radius_arc_dry_run_and_apply() {
    let (s, front) = clean_board_fixture();
    let board = view(&s).target.board;
    let snapshot = s.snapshot().unwrap();
    let before = encode_documents(snapshot.clone()).unwrap();

    let mut ro = Session::with_scope(SessionScope::ReadOnly);
    ro.open_snapshot(snapshot);
    let revision = ro.revision();

    for dry_run in [true, false] {
        let request = json!({
            "board": board,
            "expected_revision": revision,
            "id": Uuid::from_u128(0x7030),
            "layer": front,
            "start": {"x_nm": 5_000_000, "y_nm": 0},
            "end": {"x_nm": 0, "y_nm": 5_000_000},
            "radius_nm": 5_000_000,
            "direction": "clockwise",
            "dry_run": dry_run,
        });
        assert_eq!(ro.execute(ROUTE_RADIUS_ARC, &request).unwrap_err().code(), crate::error_codes::ErrorCode::OutOfScope);
        assert_eq!(ro.apply(ROUTE_RADIUS_ARC, &request).unwrap_err().code(), crate::error_codes::ErrorCode::OutOfScope);
    }

    assert_eq!(ro.revision(), revision);
    assert_eq!(ro.inspect()["can_undo"], false);
    assert_eq!(ro.inspect()["can_redo"], false);
    assert_eq!(encode_documents(ro.snapshot().unwrap()).unwrap(), before);
}

/// Boards holding straight-via teardrops refuse radius-arc routing until combined geometry lands.
#[test]
fn teardrop_boards_refuse_radius_arc_routing() {
    let (mut s, front) = clean_board_fixture();
    let board = view(&s).target.board;
    s.apply(
        ADD_TRACKS,
        &json!({"board": board, "layer": front, "width_nm": 250_000, "points": [{"x_nm": 0, "y_nm": 0}, {"x_nm": 5_000_000, "y_nm": 0}], "expected_revision": s.revision()}),
    )
    .unwrap();
    s.apply(ADD_VIA, &json!({"board": board, "at": {"x_nm": 0, "y_nm": 0}, "expected_revision": s.revision()})).unwrap();
    let track = view(&s).tracks()[0].id;
    let via = view(&s).vias()[0].id;
    let params = Parameters { length: Length::Percent(20), max_length_nm: None, width_pct: 95, max_width_nm: None };
    s.execute(
        EDIT_TEARDROPS,
        &json!({"board": board, "expected_revision": s.revision(), "edits": {"add": [{"id": Uuid::from_u128(50), "via": via, "track": track, "parameters": params}], "remove": []}}),
    )
    .unwrap();
    assert_eq!(view(&s).teardrops().len(), 1);

    let err = s
        .execute(
            ROUTE_RADIUS_ARC,
            &json!({
                "board": board,
                "expected_revision": s.revision(),
                "id": Uuid::from_u128(51),
                "layer": front,
                "start": {"x_nm": 5_000_000, "y_nm": 0},
                "end": {"x_nm": 0, "y_nm": 5_000_000},
                "radius_nm": 5_000_000,
                "direction": "clockwise",
            }),
        )
        .unwrap_err();
    assert_unavailable(err, crate::board::teardrop::UNSUPPORTED);
    assert!(view(&s).arc_tracks().is_empty());
}

#[derive(Debug, Default)]
struct RadiusLog(Mutex<Vec<CommittedEdit>>);
impl EditObserver for RadiusLog {
    fn opened(&self, _project: Arc<Project>) {}
    fn committed(&self, edit: CommittedEdit) {
        self.0.lock().unwrap().push(edit);
    }
}

/// Both `apply` and `execute` notify the edit observer once on commit and never on `dry_run` or error.
#[test]
fn radius_arc_apply_and_execute_notify_observer_once_per_commit() {
    for execute in [false, true] {
        let (mut s, front) = clean_board_fixture();
        let board = view(&s).target.board;
        let log = Arc::new(RadiusLog::default());
        s.observe_edits(Some(log.clone()));

        let mut request = json!({
            "board": board,
            "expected_revision": s.revision(),
            "id": Uuid::from_u128(0x7020),
            "layer": front,
            "start": {"x_nm": 5_000_000, "y_nm": 0},
            "end": {"x_nm": 0, "y_nm": 5_000_000},
            "radius_nm": 5_000_000,
            "direction": "clockwise",
            "dry_run": true,
        });
        if execute {
            s.execute(ROUTE_RADIUS_ARC, &request).unwrap();
        } else {
            s.apply(ROUTE_RADIUS_ARC, &request).unwrap();
        }
        assert!(log.0.lock().unwrap().is_empty());

        request["dry_run"] = json!(false);
        if execute {
            s.execute(ROUTE_RADIUS_ARC, &request).unwrap();
        } else {
            s.apply(ROUTE_RADIUS_ARC, &request).unwrap();
        }
        {
            let events = log.0.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].command, ROUTE_RADIUS_ARC);
            assert_eq!(events[0].params, request);
            assert_eq!(events[0].revision, s.revision());
            assert!(Arc::ptr_eq(&events[0].project, &s.snapshot().unwrap()));
        }

        // Clearing via SET_ARCS works seamlessly on the routed arc record.
        s.apply(SET_ARCS, &json!({"board": board, "expected_revision": s.revision(), "arcs": []})).unwrap();
        assert!(view(&s).arc_tracks().is_empty());
    }
}
