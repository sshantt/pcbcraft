//! Per-layer pad stacks for through vias: storage, commands, connectivity, DRC, fabrication,
//! topology edits, clipboard, teardrops, and backward compatibility.
use super::*;
use crate::{
    ADD_TRACKS, ADD_VIA, INITIALIZE_BOARD_SETUP, REFILL_ZONES, SET_COPPER_LOCKED, SET_VIA_PAD_STACK, SET_VIA_SIZE, Session,
    board::{
        clipboard::{COPY, PASTE},
        drc::{
            Kind, Rules,
            dirty::{ChangeKind, EditDelta},
            tests::outline,
        },
        setup::BoardSetup,
        teardrop::{Length, Parameters as TeardropParams, ViaTeardrop},
        track::tests::view,
        zones::{ADD_ZONE, Options as ZoneOptions},
    },
    persistence::{CURRENT_BOARD_FORMAT, Documents, decode_documents, encode_documents, test_board_path},
    schematic::Point,
};
use serde_json::{Value, json};
use uuid::Uuid;

const VIA_PADSTACK_BOARD_FORMAT: &str = "pcbcraft-board/69";
const VIA_PROTECTION_BOARD_FORMAT: &str = "pcbcraft-board/68";
const WINDOWED_PASTE_BOARD_FORMAT: &str = "pcbcraft-board/67";
const LOCAL_NETS_BOARD_FORMAT: &str = "pcbcraft-board/66";

fn pt(x_nm: i64, y_nm: i64) -> Point {
    Point { x_nm, y_nm }
}

/// Build a 4-layer routed board with two distinct nets, an accepted baseline, and a closed outline.
fn four_layer_fixture() -> Session {
    let mut session = crate::board::ratsnest::tests::fixture();
    let symbols: Vec<_> = session.project().unwrap().symbols.iter().map(|symbol| symbol.id()).collect();
    session
        .apply(
            crate::CONNECT_PINS,
            &json!({
                "from": {"symbol": symbols[1], "terminal": "2"},
                "to": {"symbol": symbols[2], "terminal": "2"},
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    session
        .apply(INITIALIZE_BOARD_SETUP, &json!({"copper_layers": 4, "resolve_existing_footprints": true, "expected_revision": session.revision()}))
        .unwrap();
    session.apply(crate::board::update::INITIALIZE_BASELINE, &json!({"expected_revision": session.revision()})).unwrap();
    outline(&mut session);
    session
}

/// Save the session and return the documents, board path, and parsed board JSON.
fn save_board(session: &Session) -> (Documents, String, Value) {
    let documents = encode_documents(session.snapshot().unwrap()).unwrap();
    let path = test_board_path(&documents);
    let board = serde_json::from_slice(&documents[&path]).unwrap();
    (documents, path, board)
}

/// Return `[front, inner1, inner2, back]` copper layer UUIDs of a 4-layer board.
fn four_copper(session: &Session) -> [Uuid; 4] {
    let order = view(session).copper_order();
    assert_eq!(order.len(), 4, "expected 4 copper layers");
    [order[0], order[1], order[2], order[3]]
}

/// A uniform via without a pad stack keeps legacy storage, flashes every copper layer, stays
/// tented on both mask layers, and exposes resolved lands, hole, and masks in `inspect_vias`.
#[test]
fn uniform_via_keeps_legacy_format_and_tented_masks() {
    let mut session = four_layer_fixture();
    let [front, inner1, inner2, back] = four_copper(&session);
    let at = pt(20_000_000, 20_000_000);
    session.apply(ADD_VIA, &json!({"at": at, "via_diameter_nm": 600_000, "via_drill_nm": 300_000, "expected_revision": session.revision()})).unwrap();

    let (saved, _, board) = save_board(&session);
    assert_eq!(board["format"], CURRENT_BOARD_FORMAT);
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(encode_documents(reopened).unwrap(), saved);

    let inspected = view(&session).inspect_vias();
    assert_eq!(inspected.len(), 1);
    assert_eq!(inspected[0]["hole"], json!({"diameter_nm": 300_000, "plating": "plated", "shape": "circle", "span": "through"}));
    assert_eq!(inspected[0]["resolved_mask"], json!({"front": null, "back": null}));
    let lands = inspected[0]["resolved_lands"].as_array().unwrap();
    assert_eq!(lands.len(), 4);
    for (idx, layer) in [front, inner1, inner2, back].into_iter().enumerate() {
        assert_eq!(lands[idx]["layer"], json!(layer));
        assert_eq!(lands[idx]["shape"], json!("circle"));
        assert_eq!(lands[idx]["diameter_nm"], json!(600_000));
    }

    let files = view(&session).fabrication_outputs().unwrap();
    let copper_files: Vec<_> = files.iter().filter(|file| file.contents.contains("TF.FileFunction,Copper,")).collect();
    assert_eq!(copper_files.len(), 4, "expected 4 copper Gerber files: {:?}", files.iter().map(|f| &f.name).collect::<Vec<_>>());
    for file in &copper_files {
        assert!(file.contents.contains("ViaPad"), "{} should flash uniform via pad", file.name);
        assert!(file.contents.contains("C,0.600000*%"), "{} should use 0.6 mm via aperture", file.name);
    }
    let mask_top = files.iter().find(|file| file.contents.contains("TF.FileFunction,Soldermask,Top")).unwrap();
    let mask_bottom = files.iter().find(|file| file.contents.contains("TF.FileFunction,Soldermask,Bot")).unwrap();
    assert!(!mask_top.contents.contains("X20000000Y-20000000D03*"), "tented via should not flash Mask_Top");
    assert!(!mask_bottom.contents.contains("X20000000Y-20000000D03*"), "tented via should not flash Mask_Bottom");
}

/// Format 69 activates lazily for via pad stacks, round-trips byte-for-byte, rejects older headers
/// with a via pad stack and format 69 without one, and reverts when cleared back to uniform.
#[test]
fn per_layer_via_pad_stack_format_69_round_trip_and_strict_gating() {
    let mut session = four_layer_fixture();
    let [front, inner1, _inner2, back] = four_copper(&session);
    let at = pt(20_000_000, 20_000_000);
    let pad_stack = json!({
        "copper": [
            {"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 800_000}},
            {"layer": {"side": "inner", "index": 1}, "feature": {"kind": "circle", "diameter_nm": 500_000}},
            {"layer": {"side": "inner", "index": 2}, "feature": {"kind": "omitted"}}
        ],
        "front_mask": {"kind": "circle", "diameter_nm": 900_000},
        "back_mask": {"kind": "omitted"}
    });
    session
        .apply(
            ADD_VIA,
            &json!({"at": at, "via_diameter_nm": 600_000, "via_drill_nm": 300_000, "pad_stack": pad_stack, "expected_revision": session.revision()}),
        )
        .unwrap();

    let (saved, path, board) = save_board(&session);
    assert_eq!(board["format"], VIA_PADSTACK_BOARD_FORMAT);
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(encode_documents(reopened.clone()).unwrap(), saved);

    let mut reopened_session = Session::default();
    reopened_session.open_snapshot(reopened);
    let inspected = view(&reopened_session).inspect_vias();
    assert_eq!(inspected[0]["resolved_mask"], json!({"front": {"shape": "circle", "diameter_nm": 900_000}, "back": null}));
    assert_eq!(
        inspected[0]["resolved_lands"],
        json!([
            {"layer": front, "shape": "circle", "diameter_nm": 800_000},
            {"layer": inner1, "shape": "circle", "diameter_nm": 500_000},
            {"layer": back, "shape": "circle", "diameter_nm": 600_000}
        ])
    );

    // Older headers carrying a via pad stack must be refused.
    let text = String::from_utf8(saved[&path].clone()).unwrap();
    for older in [VIA_PROTECTION_BOARD_FORMAT, WINDOWED_PASTE_BOARD_FORMAT, LOCAL_NETS_BOARD_FORMAT] {
        let mut downgraded = saved.clone();
        downgraded.insert(path.clone(), text.replacen(VIA_PADSTACK_BOARD_FORMAT, older, 1).into_bytes());
        let error = decode_documents(&downgraded).unwrap_err();
        assert!(error.contains("require board format 69"), "unexpected error for {older}: {error}");
    }

    // Clearing the via pad stack returns to CURRENT_BOARD_FORMAT, and format 69 alone is refused.
    let via_id = view(&session).vias()[0].id;
    session.apply(SET_VIA_PAD_STACK, &json!({"vias": [via_id], "pad_stack": null, "expected_revision": session.revision()})).unwrap();
    let (plain, path, board) = save_board(&session);
    assert_eq!(board["format"], CURRENT_BOARD_FORMAT);
    let plain_text = String::from_utf8(plain[&path].clone()).unwrap();
    let mut raised = plain.clone();
    raised.insert(path, plain_text.replacen(CURRENT_BOARD_FORMAT, VIA_PADSTACK_BOARD_FORMAT, 1).into_bytes());
    assert!(decode_documents(&raised).unwrap_err().contains("format 69 requires one"));
}

/// Gerber export flashes each layer's resolved copper diameter, omits suppressed inner lands,
/// keeps one plated drill, and emits solder-mask openings only on explicitly opened sides.
#[test]
fn per_layer_via_pad_stack_gerber_and_mask_export() {
    let mut session = four_layer_fixture();
    let at = pt(20_000_000, 20_000_000);
    session
        .apply(
            ADD_VIA,
            &json!({
                "at": at,
                "via_diameter_nm": 600_000,
                "via_drill_nm": 300_000,
                "pad_stack": {
                    "copper": [
                        {"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 800_000}},
                        {"layer": {"side": "inner", "index": 1}, "feature": {"kind": "circle", "diameter_nm": 500_000}},
                        {"layer": {"side": "inner", "index": 2}, "feature": {"kind": "omitted"}}
                    ],
                    "front_mask": {"kind": "circle", "diameter_nm": 900_000},
                    "back_mask": {"kind": "omitted"}
                },
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();

    let files = view(&session).fabrication_outputs().unwrap();
    let front_gerber = files.iter().find(|f| f.contents.contains("TF.FileFunction,Copper,L1,Top")).unwrap();
    let inner1_gerber = files.iter().find(|f| f.contents.contains("TF.FileFunction,Copper,L2,Inr")).unwrap();
    let inner2_gerber = files.iter().find(|f| f.contents.contains("TF.FileFunction,Copper,L3,Inr")).unwrap();
    let back_gerber = files.iter().find(|f| f.contents.contains("TF.FileFunction,Copper,L4,Bot")).unwrap();
    let mask_top = files.iter().find(|f| f.contents.contains("TF.FileFunction,Soldermask,Top")).unwrap();
    let mask_bottom = files.iter().find(|f| f.contents.contains("TF.FileFunction,Soldermask,Bot")).unwrap();
    let pth = files.iter().find(|f| f.name.ends_with("-PTH.drl")).unwrap();

    assert!(front_gerber.contents.contains("C,0.800000*%"), "front should emit 0.8 mm via pad");
    assert!(inner1_gerber.contents.contains("C,0.500000*%"), "inner1 should emit 0.5 mm via pad");
    assert!(!inner2_gerber.contents.contains("ViaPad"), "inner2 should omit via copper pad");
    assert!(back_gerber.contents.contains("C,0.600000*%"), "back should inherit 0.6 mm via pad");
    assert!(mask_top.contents.contains("C,0.900000*%"), "front mask should emit 0.9 mm opening");
    assert!(mask_top.contents.contains("X20000000Y-20000000D03*"), "front mask should flash via opening");
    assert!(!mask_bottom.contents.contains("X20000000Y-20000000D03*"), "back mask should remain tented");
    assert!(pth.contents.contains("C0.300"), "PTH drill file should carry the 0.3 mm plated drill");

    // Flip mask openings: tent front, open back at 0.7 mm.
    let via_id = view(&session).vias()[0].id;
    session
        .apply(
            SET_VIA_PAD_STACK,
            &json!({
                "vias": [via_id],
                "pad_stack": {
                    "copper": [
                        {"layer": {"side": "inner", "index": 2}, "feature": {"kind": "omitted"}}
                    ],
                    "front_mask": {"kind": "omitted"},
                    "back_mask": {"kind": "circle", "diameter_nm": 700_000}
                },
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    let files = view(&session).fabrication_outputs().unwrap();
    let mask_top = files.iter().find(|f| f.contents.contains("TF.FileFunction,Soldermask,Top")).unwrap();
    let mask_bottom = files.iter().find(|f| f.contents.contains("TF.FileFunction,Soldermask,Bot")).unwrap();
    assert!(!mask_top.contents.contains("X20000000Y-20000000D03*"), "front mask should now be tented");
    assert!(mask_bottom.contents.contains("C,0.700000*%"), "back mask should emit 0.7 mm opening");
    assert!(mask_bottom.contents.contains("X20000000Y-20000000D03*"), "back mask should flash via opening");
}

/// Connectivity, clearance, and zone pours respect each layer's copper land and still treat the
/// plated drill barrel as conductive on a layer whose copper land is omitted.
#[test]
fn per_layer_via_connectivity_clearance_and_plated_barrel_on_omitted_layer() {
    let mut session = four_layer_fixture();
    let [front, inner1, inner2, _back] = four_copper(&session);
    let via_at = pt(20_000_000, 20_000_000);
    // Connect via to Net A (`ACCEPTED`, fp0 pad "2", at x≈16 mm) and feeder to Net B (fp1 pad "1", at x≈8 mm).
    let fp0 = view(&session).footprints().next().unwrap();
    let net_a_pad = fp0.pads.iter().find(|p| p.number == "2").unwrap().center;
    let fp1 = view(&session).footprints().nth(1).unwrap();
    let net_b_pad = fp1.pads.iter().find(|p| p.number == "1").unwrap().center;

    session
        .apply(
            ADD_VIA,
            &json!({
                "at": via_at,
                "via_diameter_nm": 600_000,
                "via_drill_nm": 300_000,
                "pad_stack": {
                    "copper": [
                        {"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 800_000}},
                        {"layer": {"side": "inner", "index": 1}, "feature": {"kind": "circle", "diameter_nm": 500_000}},
                        {"layer": {"side": "inner", "index": 2}, "feature": {"kind": "omitted"}}
                    ]
                },
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    let via_id = view(&session).vias()[0].id;
    // Connect via to Net A on Front.
    session
        .apply(ADD_TRACKS, &json!({"layer": front, "width_nm": 200_000, "points": [net_a_pad, via_at], "expected_revision": session.revision()}))
        .unwrap();

    // Probe track width = 0.2 mm (half = 0.1 mm):
    // - Front land radius = 0.40 mm -> touches at dx = 0.45 mm.
    // - Inner1 land radius = 0.25 mm -> misses at dx = 0.45 mm, touches at dx = 0.32 mm.
    // - Inner2 land omitted, plated barrel radius = 0.15 mm -> misses at dx = 0.32 mm, touches at dx = 0.22 mm.
    let add_probe = |session: &mut Session, layer: Uuid, dx: i64| -> Uuid {
        let before: std::collections::BTreeSet<_> = view(session).tracks().iter().map(|t| t.id).collect();
        session
            .apply(
                ADD_TRACKS,
                &json!({
                    "layer": layer,
                    "width_nm": 200_000,
                    "points": [pt(via_at.x_nm + dx, via_at.y_nm), pt(via_at.x_nm + 4_000_000, via_at.y_nm)],
                    "expected_revision": session.revision(),
                }),
            )
            .unwrap();
        view(session).tracks().iter().find(|t| !before.contains(&t.id)).unwrap().id
    };

    let front_touch = add_probe(&mut session, front, 450_000);
    let inner1_miss = add_probe(&mut session, inner1, 450_000);
    let inner2_miss = add_probe(&mut session, inner2, 320_000);

    let copper = view(&session).copper().unwrap();
    assert_eq!(copper.tracks[&front_touch], copper.vias[&via_id], "front 0.8 mm land should contact at dx=0.45 mm");
    assert_ne!(copper.tracks[&inner1_miss], copper.vias[&via_id], "inner1 0.5 mm land should NOT contact at dx=0.45 mm");
    assert_ne!(copper.tracks[&inner2_miss], copper.vias[&via_id], "inner2 omitted land should NOT contact at dx=0.32 mm");

    // Touch Inner1 at dx=0.32 mm (y offset 0 -> use negative x so probes don't collide).
    let before: std::collections::BTreeSet<_> = view(&session).tracks().iter().map(|t| t.id).collect();
    session
        .apply(
            ADD_TRACKS,
            &json!({
                "layer": inner1,
                "width_nm": 200_000,
                "points": [pt(via_at.x_nm - 320_000, via_at.y_nm), pt(via_at.x_nm - 4_000_000, via_at.y_nm)],
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    let inner1_touch = view(&session).tracks().iter().find(|t| !before.contains(&t.id)).unwrap().id;
    // Touch Inner2 plated barrel at dx=0.22 mm (<= 0.15 + 0.10 = 0.25 mm) on negative x.
    let before: std::collections::BTreeSet<_> = view(&session).tracks().iter().map(|t| t.id).collect();
    session
        .apply(
            ADD_TRACKS,
            &json!({
                "layer": inner2,
                "width_nm": 200_000,
                "points": [pt(via_at.x_nm - 220_000, via_at.y_nm), pt(via_at.x_nm - 4_000_000, via_at.y_nm)],
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    let inner2_barrel_touch = view(&session).tracks().iter().find(|t| !before.contains(&t.id)).unwrap().id;

    let copper = view(&session).copper().unwrap();
    assert_eq!(copper.tracks[&inner1_touch], copper.vias[&via_id], "inner1 0.5 mm land should contact at dx=0.32 mm");
    assert_eq!(copper.tracks[&inner2_barrel_touch], copper.vias[&via_id], "inner2 omitted layer must still contact plated barrel at dx=0.22 mm");

    // Clearance check on foreign Net B track routed to (via_at.x, via_at.y + dy):
    // Connect a Net B feeder track on Inner2 first, then test clearance to the omitted-layer barrel.
    let mut clear_session = four_layer_fixture();
    let [c_front, c_inner1, c_inner2, _] = four_copper(&clear_session);
    clear_session
        .apply(
            ADD_VIA,
            &json!({
                "at": via_at,
                "via_diameter_nm": 600_000,
                "via_drill_nm": 300_000,
                "pad_stack": {
                    "copper": [
                        {"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 800_000}},
                        {"layer": {"side": "inner", "index": 1}, "feature": {"kind": "circle", "diameter_nm": 500_000}},
                        {"layer": {"side": "inner", "index": 2}, "feature": {"kind": "omitted"}}
                    ]
                },
                "expected_revision": clear_session.revision(),
            }),
        )
        .unwrap();
    clear_session
        .apply(
            ADD_TRACKS,
            &json!({"layer": c_front, "width_nm": 200_000, "points": [net_a_pad, via_at], "expected_revision": clear_session.revision()}),
        )
        .unwrap();
    // Bring Net B to a feeder via on the left (so front feeders do not cross), then run a horizontal Net B track at y = via_at.y + 550_000:
    // Track width 0.2 mm -> near edge is at dy = 0.45 mm.
    // On Inner1 (radius 0.25 mm): gap = 0.20 mm >= 0.20 mm -> PASS!
    // On Inner2 (barrel radius 0.15 mm): gap = 0.30 mm >= 0.20 mm -> PASS!
    let feeder = pt(14_000_000, 20_550_000);
    clear_session
        .apply(
            ADD_TRACKS,
            &json!({"layer": c_front, "width_nm": 200_000, "points": [net_b_pad, feeder], "expected_revision": clear_session.revision()}),
        )
        .unwrap();
    clear_session
        .apply(ADD_VIA, &json!({"at": feeder, "via_diameter_nm": 600_000, "via_drill_nm": 300_000, "expected_revision": clear_session.revision()}))
        .unwrap();
    let clear_via = view(&clear_session).vias().iter().find(|v| v.at == via_at).unwrap().id;
    let feeder_via = view(&clear_session).vias().iter().find(|v| v.at == feeder).unwrap().id;
    let clear_copper = view(&clear_session).copper().unwrap();
    assert_ne!(clear_copper.vias[&clear_via], clear_copper.vias[&feeder_via], "test vias must sit on distinct nets");
    clear_session
        .apply(
            ADD_TRACKS,
            &json!({"layer": c_inner1, "width_nm": 200_000, "points": [feeder, pt(via_at.x_nm, via_at.y_nm + 550_000)], "expected_revision": clear_session.revision()}),
        )
        .unwrap();
    let rules = Rules { clearance_nm: 200_000, ..Rules::default() };
    let clearance_violations =
        |s: &Session| -> usize { view(s).check_design(rules).violations.into_iter().filter(|v| v.kind == Kind::Clearance).count() };
    assert_eq!(clearance_violations(&clear_session), 0, "inner1 track at dy=0.55 mm clears 0.5 mm inner1 land by 0.20 mm");

    // Moving a Net B track on Inner2 to dy = 0.35 mm (near edge 0.25 mm -> 0.10 mm from 0.15 mm barrel) MUST trip Clearance!
    clear_session
        .apply(
            ADD_TRACKS,
            &json!({
                "layer": c_inner2,
                "width_nm": 200_000,
                "points": [feeder, pt(14_000_000, via_at.y_nm + 350_000), pt(via_at.x_nm, via_at.y_nm + 350_000)],
                "expected_revision": clear_session.revision(),
            }),
        )
        .unwrap();
    assert!(
        clearance_violations(&clear_session) > 0,
        "inner2 foreign track 0.10 mm from plated barrel must violate 0.20 mm clearance even with omitted copper land"
    );

    // Zone fill on Inner2 (omitted land) for Net B must keep out around the barrel without shorting.
    let net_b_target = view(&clear_session).net_class_target_for_copper(&feeder_via.to_string()).unwrap().unwrap();
    let zone_points = vec![pt(18_000_000, 18_000_000), pt(22_000_000, 18_000_000), pt(22_000_000, 22_000_000), pt(18_000_000, 22_000_000)];
    clear_session
        .apply(
            ADD_ZONE,
            &json!({
                "layer": c_inner2,
                "target": net_b_target,
                "options": ZoneOptions { clearance_nm: Some(200_000), ..ZoneOptions::default() },
                "points": zone_points,
                "expected_revision": clear_session.revision(),
            }),
        )
        .unwrap();
    clear_session.apply(REFILL_ZONES, &json!({})).unwrap();
    let fill = view(&clear_session).filled_zones().unwrap().unwrap();
    assert_eq!(fill.zones.len(), 1);
    assert!(!fill.zones[0].islands.is_empty(), "zone on inner2 should pour around the via barrel");
    // A point inside the omitted 0.8 mm Front land radius (dx = 0.38 mm -> > 0.15 + 0.20 = 0.35 mm barrel clearance)
    // should be filled on Inner2, whereas the center of the barrel must be empty!
    let contains = |x: i64, y: i64| -> bool {
        fill.zones[0].islands.iter().any(|island| {
            let probe = pcbcraft_geometry::planar::Regions::circle([x, y], 2_000).unwrap();
            island.region.boolean(&probe, pcbcraft_geometry::planar::Operation::Intersection).is_ok_and(|r| !r.is_empty())
        })
    };
    assert!(!contains(via_at.x_nm, via_at.y_nm), "zone must keep out of plated barrel on omitted layer");
    assert!(
        contains(via_at.x_nm + 380_000, via_at.y_nm),
        "zone on omitted inner2 layer should pour past barrel clearance (inside front 0.8 mm footprint)"
    );
}

/// DRC checks ViaDiameter and AnnularRing on every non-omitted copper land without false positives
/// on omitted layers, and dirty-region tracking detects via pad-stack edits.
#[test]
fn per_layer_via_drc_annular_ring_diameter_and_dirty_tracking() {
    let mut session = four_layer_fixture();
    let at = pt(20_000_000, 20_000_000);
    session.apply(ADD_VIA, &json!({"at": at, "via_diameter_nm": 600_000, "via_drill_nm": 300_000, "expected_revision": session.revision()})).unwrap();
    let via_id = view(&session).vias()[0].id;
    let rules = Rules { min_via_diameter_nm: 500_000, min_annular_ring_nm: 100_000, min_via_drill_nm: 200_000, ..Rules::default() };
    let via_violations = |s: &Session| -> Vec<_> {
        view(s)
            .check_design(rules)
            .violations
            .into_iter()
            .filter(|v| matches!(v.kind, Kind::ViaDiameter | Kind::AnnularRing | Kind::ViaDrill))
            .collect()
    };
    assert!(via_violations(&session).is_empty());

    let board = view(&session).target;
    let q_before = session.clearance_query_with_rules(board, &json!({})).unwrap();

    // Inner1 at 450_000 nm fails both min_via_diameter (500_000) and min_annular_ring (75_000 < 100_000).
    // Inner2 omitted must NOT cause any false annular-ring or via-diameter failure.
    session
        .apply(
            SET_VIA_PAD_STACK,
            &json!({
                "vias": [via_id],
                "pad_stack": {
                    "copper": [
                        {"layer": {"side": "inner", "index": 1}, "feature": {"kind": "circle", "diameter_nm": 450_000}},
                        {"layer": {"side": "inner", "index": 2}, "feature": {"kind": "omitted"}}
                    ]
                },
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    let q_after_copper = session.clearance_query_with_rules(board, &json!({})).unwrap();
    let delta_copper = EditDelta::between_geometry_edits(&q_before, &q_after_copper).unwrap();
    assert!(!delta_copper.is_empty(), "copper pad-stack change must register in EditDelta");

    let violations = via_violations(&session);
    assert_eq!(violations.iter().filter(|v| v.kind == Kind::ViaDiameter).count(), 1);
    assert_eq!(violations.iter().filter(|v| v.kind == Kind::AnnularRing).count(), 1);

    // Raise Inner1 to 500_000 nm (ring = 100_000 nm) while keeping Inner2 omitted: DRC passes cleanly.
    session
        .apply(
            SET_VIA_PAD_STACK,
            &json!({
                "vias": [via_id],
                "pad_stack": {
                    "copper": [
                        {"layer": {"side": "inner", "index": 1}, "feature": {"kind": "circle", "diameter_nm": 500_000}},
                        {"layer": {"side": "inner", "index": 2}, "feature": {"kind": "omitted"}}
                    ]
                },
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    assert!(via_violations(&session).is_empty(), "omitted inner2 must not fail DRC");

    // Mask-only edit also triggers EditDelta.
    let q_before_mask = session.clearance_query_with_rules(board, &json!({})).unwrap();
    session
        .apply(
            SET_VIA_PAD_STACK,
            &json!({
                "vias": [via_id],
                "pad_stack": {
                    "copper": [
                        {"layer": {"side": "inner", "index": 1}, "feature": {"kind": "circle", "diameter_nm": 500_000}},
                        {"layer": {"side": "inner", "index": 2}, "feature": {"kind": "omitted"}}
                    ],
                    "front_mask": {"kind": "circle", "diameter_nm": 700_000}
                },
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    let q_after_mask = session.clearance_query_with_rules(board, &json!({})).unwrap();
    let delta_mask = EditDelta::between_geometry_edits(&q_before_mask, &q_after_mask).unwrap();
    assert!(delta_mask.changes().iter().any(|change| change.change == ChangeKind::Modified), "mask-only pad-stack edit must trigger EditDelta");
}

/// Command validation, undo/redo, dry_run, no-op stability, lock/short/topology refusals,
/// clipboard format 14 round-trip & stackup rejection, and teardrop resolution on per-layer vias.
#[test]
fn via_pad_stack_commands_topology_clipboard_and_teardrop() {
    let mut session = four_layer_fixture();
    let [front, _inner1, inner2, _back] = four_copper(&session);
    let at = pt(20_000_000, 20_000_000);
    session.apply(ADD_VIA, &json!({"at": at, "via_diameter_nm": 600_000, "via_drill_nm": 300_000, "expected_revision": session.revision()})).unwrap();
    let via_id = view(&session).vias()[0].id;

    let stack = json!({
        "copper": [
            {"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 800_000}},
            {"layer": {"side": "inner", "index": 2}, "feature": {"kind": "omitted"}}
        ],
        "front_mask": {"kind": "circle", "diameter_nm": 900_000}
    });

    // Apply, then repeat as a no-op (revision stays unchanged), then undo/redo.
    let rev = session.revision();
    session.apply(SET_VIA_PAD_STACK, &json!({"vias": [via_id], "pad_stack": stack, "expected_revision": rev})).unwrap();
    let rev_set = session.revision();
    assert_eq!(rev_set, rev + 1);
    session.apply(SET_VIA_PAD_STACK, &json!({"vias": [via_id], "pad_stack": stack, "expected_revision": rev_set})).unwrap();
    assert_eq!(session.revision(), rev_set, "unchanged via pad_stack must be a no-op");
    session.apply("edit.undo", &Value::Null).unwrap();
    assert!(!view(&session).vias()[0].has_pad_stack());
    session.apply("edit.redo", &Value::Null).unwrap();
    assert!(view(&session).vias()[0].has_pad_stack());

    // Invalid pad stacks are refused cleanly.
    for bad in [
        // Override diameter <= drill_nm (300_000)
        json!({"copper": [{"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 300_000}}]}),
        // Out-of-range inner index on 4-layer board
        json!({"copper": [{"layer": {"side": "inner", "index": 3}, "feature": {"kind": "omitted"}}]}),
        // All 4 copper layers omitted
        json!({"copper": [
            {"layer": {"side": "front"}, "feature": {"kind": "omitted"}},
            {"layer": {"side": "inner", "index": 1}, "feature": {"kind": "omitted"}},
            {"layer": {"side": "inner", "index": 2}, "feature": {"kind": "omitted"}},
            {"layer": {"side": "back"}, "feature": {"kind": "omitted"}}
        ]}),
        // Duplicate selector
        json!({"copper": [
            {"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 700_000}},
            {"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 800_000}}
        ]}),
    ] {
        assert!(
            session.apply(SET_VIA_PAD_STACK, &json!({"vias": [via_id], "pad_stack": bad, "expected_revision": session.revision()})).is_err(),
            "expected refusal for {bad}"
        );
    }

    // SET_VIA_SIZE raising drill_nm >= an existing copper override (800_000) is refused.
    assert!(
        session
            .apply(
                SET_VIA_SIZE,
                &json!({"vias": [via_id], "via_diameter_nm": 1_000_000, "via_drill_nm": 800_000, "expected_revision": session.revision()})
            )
            .is_err()
    );

    // Locked via is refused.
    let board = view(&session).target.board;
    session.apply(SET_COPPER_LOCKED, &json!({"board": board, "vias": [via_id], "locked": true, "expected_revision": session.revision()})).unwrap();
    assert!(session.apply(SET_VIA_PAD_STACK, &json!({"vias": [via_id], "pad_stack": null, "expected_revision": session.revision()})).is_err());
    session.apply(SET_COPPER_LOCKED, &json!({"board": board, "vias": [via_id], "locked": false, "expected_revision": session.revision()})).unwrap();

    // Board setup topology change removing Inner2 (referenced by via pad_stack) is refused.
    let before_setup = view(&session).setup().unwrap();
    let two_layer_setup = BoardSetup::preset(2).unwrap();
    assert!(
        validate_topology_change(&view(&session).project().board, before_setup, &two_layer_setup).is_err(),
        "removing copper layers referenced by a via pad_stack must be refused"
    );

    // Clipboard format 14: copy preserves via pad_stack and pastes on 4-layer, refused on 2-layer.
    let copied = session.execute(COPY, &json!({"items": {"vias": [via_id]}, "expected_revision": session.revision()})).unwrap();
    let text = copied["clipboard"].as_str().unwrap().to_owned();
    assert!(text.contains("\"pcbcraft-clipboard/14\""), "clipboard with via pad_stack must use format 14: {text}");
    session.apply(PASTE, &json!({"text": text, "x_nm": 25_000_000, "y_nm": 20_000_000, "expected_revision": session.revision()})).unwrap();
    assert_eq!(view(&session).vias().len(), 2);
    assert_eq!(view(&session).vias()[0].pad_stack, view(&session).vias()[1].pad_stack);

    // Pasting the same format-14 snippet (referencing inner 2) onto a 2-layer board is refused.
    let mut two_layer = crate::board::track::tests::routed_fixture();
    assert!(
        two_layer.apply(PASTE, &json!({"text": text, "x_nm": 25_000_000, "y_nm": 20_000_000, "expected_revision": two_layer.revision()})).is_err(),
        "pasting inner-2 via pad_stack onto 2-layer board must be refused"
    );

    // Teardrop resolves against Front (0.8 mm) and refuses (NoTaper) on omitted Inner2.
    session
        .apply(
            ADD_TRACKS,
            &json!({"layer": front, "width_nm": 200_000, "points": [at, pt(at.x_nm + 2_000_000, at.y_nm)], "expected_revision": session.revision()}),
        )
        .unwrap();
    let front_track = view(&session).tracks().iter().find(|t| t.layer == front && (t.start == at || t.end == at)).unwrap().id;
    session
        .apply(
            ADD_TRACKS,
            &json!({"layer": inner2, "width_nm": 200_000, "points": [at, pt(at.x_nm + 2_000_000, at.y_nm)], "expected_revision": session.revision()}),
        )
        .unwrap();
    let inner2_track = view(&session).tracks().iter().find(|t| t.layer == inner2 && (t.start == at || t.end == at)).unwrap().id;
    let params = TeardropParams { length: Length::Percent(20), max_length_nm: None, width_pct: 90, max_width_nm: None };
    let td_front = ViaTeardrop { id: Uuid::from_u128(1), board: view(&session).target, via: via_id, track: front_track, parameters: params };
    let td_inner2 = ViaTeardrop { id: Uuid::from_u128(2), board: view(&session).target, via: via_id, track: inner2_track, parameters: params };
    assert!(td_front.derive(view(&session)).is_ok(), "teardrop on 0.8 mm front via land should derive");
    assert_eq!(td_inner2.derive(view(&session)), Err(crate::board::teardrop::Error::NoTaper));
}

/// Format 69 carries both via pad stacks and via protection, clearing the pad stack returns to
/// format 68 while protection remains, and explicit per-face mask overrides take precedence over
/// via protection while unoverridden faces inherit effective protection.
#[test]
fn via_pad_stack_interacts_cleanly_with_via_protection() {
    let mut session = four_layer_fixture();
    let at = pt(20_000_000, 20_000_000);
    let board_id = view(&session).target.board;
    session.apply(ADD_VIA, &json!({"at": at, "via_diameter_nm": 600_000, "via_drill_nm": 300_000, "expected_revision": session.revision()})).unwrap();
    let via_id = view(&session).vias()[0].id;

    // Set via protection to "open" (format 68): both faces open at via.diameter_nm (600_000).
    session
        .apply(
            crate::SET_VIA_PROTECTION,
            &json!({"board": board_id, "vias": [via_id], "protection": "open", "expected_revision": session.revision()}),
        )
        .unwrap();
    let (_, _, board_68) = save_board(&session);
    assert_eq!(board_68["format"], VIA_PROTECTION_BOARD_FORMAT);
    assert_eq!(
        view(&session).inspect_vias()[0]["resolved_mask"],
        json!({"front": {"shape": "circle", "diameter_nm": 600_000}, "back": {"shape": "circle", "diameter_nm": 600_000}})
    );

    // Add a pad stack overriding front_mask to omitted (tented) while leaving back_mask unset:
    // front stays tented, back inherits "open" (600_000), and storage upgrades to format 69.
    session
        .apply(
            SET_VIA_PAD_STACK,
            &json!({
                "vias": [via_id],
                "pad_stack": {
                    "copper": [{"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 800_000}}],
                    "front_mask": {"kind": "omitted"}
                },
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    let (saved_69, _, board_69) = save_board(&session);
    assert_eq!(board_69["format"], VIA_PADSTACK_BOARD_FORMAT);
    let reopened = decode_documents(&saved_69).unwrap();
    assert_eq!(encode_documents(reopened).unwrap(), saved_69);
    assert_eq!(view(&session).inspect_vias()[0]["resolved_mask"], json!({"front": null, "back": {"shape": "circle", "diameter_nm": 600_000}}));
    let outputs = view(&session).fabrication_outputs().unwrap();
    let mask_top = outputs.iter().find(|o| o.name.ends_with("-Mask_Top.gbr")).unwrap();
    let mask_bottom = outputs.iter().find(|o| o.name.ends_with("-Mask_Bottom.gbr")).unwrap();
    assert!(!mask_top.contents.contains("X20000000Y-20000000D03*"), "front_mask omitted overrides open protection");
    assert!(mask_bottom.contents.contains("X20000000Y-20000000D03*"), "unset back_mask inherits open protection");

    // Clearing the pad stack drops back to format 68 because via protection is still present.
    session.apply(SET_VIA_PAD_STACK, &json!({"vias": [via_id], "pad_stack": null, "expected_revision": session.revision()})).unwrap();
    let (_, _, board_after) = save_board(&session);
    assert_eq!(board_after["format"], VIA_PROTECTION_BOARD_FORMAT);
}

/// Without an explicit mask override on an outer face, open via protection resolves the opening
/// from that face's copper land diameter and stays covered when the outer land is omitted.
#[test]
fn via_protection_open_uses_resolved_outer_copper_land_and_respects_omitted_land() {
    let mut session = four_layer_fixture();
    let at = pt(20_000_000, 20_000_000);
    let board_id = view(&session).target.board;
    session
        .apply(
            ADD_VIA,
            &json!({
                "at": at,
                "via_diameter_nm": 600_000,
                "via_drill_nm": 300_000,
                "pad_stack": {
                    "copper": [
                        {"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 800_000}},
                        {"layer": {"side": "back"}, "feature": {"kind": "omitted"}}
                    ]
                },
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    let via_id = view(&session).vias()[0].id;
    session
        .apply(
            crate::SET_VIA_PROTECTION,
            &json!({"board": board_id, "vias": [via_id], "protection": "open", "expected_revision": session.revision()}),
        )
        .unwrap();

    // Front opens at the overridden 0.8 mm copper land; Back stays covered because its land is omitted.
    assert_eq!(view(&session).inspect_vias()[0]["resolved_mask"], json!({"front": {"shape": "circle", "diameter_nm": 800_000}, "back": null}));
    let outputs = view(&session).fabrication_outputs().unwrap();
    let mask_top = outputs.iter().find(|o| o.name.ends_with("-Mask_Top.gbr")).unwrap();
    let mask_bottom = outputs.iter().find(|o| o.name.ends_with("-Mask_Bottom.gbr")).unwrap();
    assert!(mask_top.contents.contains("C,0.800000*"), "Mask_Top should open at resolved 0.8 mm front land: {}", mask_top.contents);
    assert!(mask_top.contents.contains("X20000000Y-20000000D03*"));
    assert!(!mask_bottom.contents.contains("X20000000Y-20000000D03*"), "Mask_Bottom should stay covered when back copper land is omitted");

    // An explicit back_mask opening still overrides the omitted back copper land.
    session
        .apply(
            SET_VIA_PAD_STACK,
            &json!({
                "vias": [via_id],
                "pad_stack": {
                    "copper": [
                        {"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 800_000}},
                        {"layer": {"side": "back"}, "feature": {"kind": "omitted"}}
                    ],
                    "back_mask": {"kind": "circle", "diameter_nm": 500_000}
                },
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    assert_eq!(
        view(&session).inspect_vias()[0]["resolved_mask"],
        json!({"front": {"shape": "circle", "diameter_nm": 800_000}, "back": {"shape": "circle", "diameter_nm": 500_000}})
    );

    // One-sided tenting opens the uncovered face at its own overridden outer copper land diameter.
    session
        .apply(
            SET_VIA_PAD_STACK,
            &json!({
                "vias": [via_id],
                "pad_stack": {
                    "copper": [
                        {"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 800_000}},
                        {"layer": {"side": "back"}, "feature": {"kind": "circle", "diameter_nm": 900_000}}
                    ]
                },
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    session
        .apply(
            crate::SET_VIA_PROTECTION,
            &json!({"board": board_id, "vias": [via_id], "protection": "tented_top", "expected_revision": session.revision()}),
        )
        .unwrap();
    assert_eq!(view(&session).inspect_vias()[0]["resolved_mask"], json!({"front": null, "back": {"shape": "circle", "diameter_nm": 900_000}}));
    session
        .apply(
            crate::SET_VIA_PROTECTION,
            &json!({"board": board_id, "vias": [via_id], "protection": "tented_bottom", "expected_revision": session.revision()}),
        )
        .unwrap();
    assert_eq!(view(&session).inspect_vias()[0]["resolved_mask"], json!({"front": {"shape": "circle", "diameter_nm": 800_000}, "back": null}));
}

/// Compound route validation indexes every conductive layer group of a per-layer via by its
/// first layer so an outer-land contact is checked against the outer land, not an omitted barrel.
#[test]
fn per_layer_via_compound_reshape_matches_each_layer_group_contour() {
    let mut session = four_layer_fixture();
    let front = view(&session).copper_order()[0];
    let at = pt(20_000_000, 20_000_000);
    session
        .apply(
            ADD_VIA,
            &json!({
                "at": at,
                "via_diameter_nm": 600_000,
                "via_drill_nm": 300_000,
                "pad_stack": {
                    "copper": [
                        {"layer": {"side": "front"}, "feature": {"kind": "circle", "diameter_nm": 1_000_000}},
                        {"layer": {"side": "back"}, "feature": {"kind": "omitted"}}
                    ]
                },
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    // Place the near end 0.4 mm off-center: inside the 1.0 mm Front land (r = 0.5 mm + 0.1 mm),
    // but outside the 0.3 mm omitted Back barrel (r = 0.15 mm + 0.1 mm).
    let near = pt(20_400_000, 20_000_000);
    let far = pt(25_000_000, 20_000_000);
    session
        .apply(ADD_TRACKS, &json!({"layer": front, "width_nm": 200_000, "points": [near, far], "expected_revision": session.revision()}))
        .unwrap();
    let track_id = view(&session).tracks().iter().find(|t| t.start == near && t.end == far).unwrap().id;

    let pivoted = pt(25_000_000, 22_000_000);
    session
        .apply(
            crate::RESHAPE_TRACKS,
            &json!({
                "tracks": [{"track": track_id, "start": near, "end": pivoted}],
                "mode": "shove",
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    let updated = view(&session).tracks().iter().find(|t| t.id == track_id).unwrap();
    assert_eq!((updated.start, updated.end), (near, pivoted));

    // Pulling the near end outside the 1.0 mm Front land is still rejected as contact loss.
    let detached = pt(21_000_000, 20_000_000);
    let err = session
        .apply(
            crate::RESHAPE_TRACKS,
            &json!({
                "tracks": [{"track": track_id, "start": detached, "end": pivoted}],
                "mode": "shove",
                "expected_revision": session.revision(),
            }),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("lose a protected copper contact"), "{err}");
}
