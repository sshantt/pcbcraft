use super::*;
use crate::{
    board::teardrop::{EDIT_TEARDROPS, Length, Parameters, Record, WidthChangeShape},
    persistence::{CURRENT_BOARD_FORMAT, JUNCTION_TEARDROP_BOARD_FORMAT, WIDTH_CHANGE_BOARD_FORMAT, decode_documents, encode_documents},
    schematic::MAX_CENTER_NM,
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const TAPER: Uuid = Uuid::from_u128(541);
const SECOND_TAPER: Uuid = Uuid::from_u128(542);

/// Synthetic endpoint joint in a closed outline, with an optional bend in the narrow leg.
fn fixture(bend: i64) -> TestResult<(Session, Uuid, Uuid)> {
    let mut s = Session::default();
    s.apply("project.new", &json!({"create_board":true}))?;
    s.apply(crate::INITIALIZE_BOARD_SETUP, &json!({"copper_layers":2,"expected_revision":s.revision()}))?;
    outline(&mut s);
    let layer = copper_layers(&s)[0];
    let joint = Point { x_nm: 8_000_000, y_nm: 4_000_000 };
    for (width_nm, end) in [(600_000, Point { x_nm: 3_000_000, ..joint }), (200_000, Point { x_nm: 12_000_000, y_nm: joint.y_nm + bend })] {
        s.apply(crate::ADD_TRACKS, &json!({"layer":layer,"width_nm":width_nm,"points":[joint,end],"expected_revision":s.revision()}))?;
    }
    let narrow = view(&s).tracks().iter().find(|t| t.width_nm == 200_000).ok_or("missing narrow track")?.id;
    let wide = view(&s).tracks().iter().find(|t| t.width_nm == 600_000).ok_or("missing wide track")?.id;
    Ok((s, narrow, wide))
}

/// Execute the same revision-checked entry point exposed to headless callers.
fn edit(s: &mut Session, options: Value) -> TestResult<Value> {
    let mut edits = json!({"add":[],"remove":[]});
    edits.as_object_mut().ok_or("expected edit object")?.extend(options.as_object().ok_or("expected options object")?.clone());
    let board = view(s).target.board;
    Ok(s.execute(EDIT_TEARDROPS, &json!({"board":board,"expected_revision":s.revision(),"edits":edits}))?["teardrops"].clone())
}

fn request(narrow: Uuid, wide: Uuid) -> Value {
    json!({"add_width_changes":[{"id":TAPER,"track":narrow,"other_track":wide}]})
}

/// Read the boundary independently from the authored input using the shared clearance query.
fn contour(s: &Session) -> TestResult<Vec<Point>> {
    let query = s.clearance_query_with_rules(view(s).target, &json!({}))?;
    let object = query.objects().iter().find(|object| object.name == TAPER.to_string()).ok_or("taper absent from clearance")?;
    Ok(object.contour.vertices().to_vec())
}

/// DRC and the independent Gerber readback see the same 1.2 mm boundary as clearance.
#[test]
fn taper_added_at_width_change_drc_clean_gerber_matches() -> TestResult {
    let (mut s, narrow, wide) = fixture(0)?;
    let report = edit(&mut s, request(narrow, wide))?;
    assert_eq!(view(&s).teardrops().len(), 1, "{report}");
    assert_eq!(view(&s).teardrops()[0].parameters.length, Length::Nanometres(1_200_000));
    let vertices = contour(&s)?;
    assert_eq!(vertices.iter().map(|p| p.x_nm).max(), Some(9_200_000));
    assert_eq!(s.execute(crate::CHECK_DESIGN, &json!({}))?["design_check"]["total"], 0);
    let fabrication = view(&s).fabrication()?;
    let origin = fabrication.origin.at;
    let mut expected: Vec<_> = vertices.iter().map(|p| Point { x_nm: p.x_nm - origin.x_nm, y_nm: origin.y_nm - p.y_nm }).collect();
    expected.push(*expected.first().ok_or("empty taper polygon")?);
    assert_eq!(conductor_polygons(&read_gerber(&fabrication.files, TOP_COPPER)), [expected]);
    assert!(conductor_polygons(&read_gerber(&fabrication.files, BOTTOM[0])).is_empty());
    Ok(())
}

/// Inventory includes an existing taper instead of replacing it, and reports sharp bends.
#[test]
fn taper_skipped_when_teardrop_present_or_angle_too_large() -> TestResult {
    let (mut s, narrow, wide) = fixture(0)?;
    edit(&mut s, request(narrow, wide))?;
    let before = s.revision();
    let report = edit(&mut s, json!({"width_change_scope":{"kind":"board"}}))?;
    assert_eq!(report["width_changes"]["skipped"][0]["reason"], "teardrop_present");
    assert_eq!(s.revision(), before);
    let (mut s, narrow, wide) = fixture(1_000_000)?;
    let report = edit(&mut s, request(narrow, wide))?;
    assert_eq!(report["width_changes"]["skipped"][0]["reason"], "angle_too_large");
    assert!(view(&s).teardrops().is_empty());
    Ok(())
}

/// An independent neighbor leaves a 0.15 mm post-taper gap and the edit reports refusal
/// without mutating snapshot, revision, or undo history.
#[test]
fn taper_refused_when_clearance_breaks() -> TestResult {
    let (mut s, narrow, wide) = fixture(0)?;
    let layer = copper_layers(&s)[0];
    s.apply(
        crate::ADD_TRACKS,
        &json!({"layer":layer,"width_nm":100_000,"points":[
        {"x_nm":8_500_000,"y_nm":4_416_667},{"x_nm":10_000_000,"y_nm":4_416_667}],"expected_revision":s.revision()}),
    )?;
    let before_rev = s.revision();
    let before_undo = s.undo.len();
    let before_bytes = encode_documents(s.snapshot().ok_or("missing snapshot")?)?;
    let report = edit(&mut s, request(narrow, wide))?;
    assert!(report["rejected"][0]["reason"].to_string().contains("copper_clearance"), "{report}");
    assert!(view(&s).teardrops().is_empty());
    assert_eq!(s.revision(), before_rev);
    assert_eq!(s.undo.len(), before_undo);
    assert_eq!(encode_documents(s.snapshot().ok_or("missing snapshot")?)?, before_bytes);
    Ok(())
}

/// Moving both endpoints together preserves the joint; changing width expands its contour.
#[test]
fn taper_regenerates_on_move_and_rewidth() -> TestResult {
    let (mut s, narrow, wide) = fixture(0)?;
    edit(&mut s, request(narrow, wide))?;
    let original = contour(&s)?;
    s.apply(crate::MOVE_TRACKS, &json!({"tracks":[narrow,wide],"dx_nm":1_000_000,"dy_nm":0,"expected_revision":s.revision()}))?;
    let moved = contour(&s)?;
    assert_eq!(moved, original.iter().map(|p| Point { x_nm: p.x_nm + 1_000_000, ..*p }).collect::<Vec<_>>());
    s.apply(crate::SET_TRACK_WIDTH, &json!({"tracks":[wide],"width_nm":800_000,"expected_revision":s.revision()}))?;
    assert_ne!(contour(&s)?, moved);
    s.apply("edit.undo", &Value::Null)?;
    assert_eq!(contour(&s)?, moved);
    s.apply(crate::DELETE_TRACKS, &json!({"tracks":[wide],"expected_revision":s.revision()}))?;
    assert!(view(&s).teardrops().is_empty());
    Ok(())
}

/// A safe edit can leave fixed copper in place; the next report identifies it as stale.
#[test]
fn auto_regen_off_keeps_and_flags_stale_tapers() -> TestResult {
    let (mut s, narrow, wide) = fixture(0)?;
    edit(&mut s, request(narrow, wide))?;
    edit(&mut s, json!({"width_change_auto_regen":false}))?;
    let original = contour(&s)?;
    s.apply(crate::MOVE_TRACKS, &json!({"tracks":[narrow,wide],"dx_nm":100_000,"dy_nm":0,"expected_revision":s.revision()}))?;
    assert_eq!(contour(&s)?, original);
    assert_eq!(edit(&mut s, json!({}))?["width_changes"]["stale"], json!([TAPER]));
    Ok(())
}

/// A round-trip through add/remove restores the exact baseline native documents.
#[test]
fn remove_width_changes_restores_bytes() -> TestResult {
    let (mut s, narrow, wide) = fixture(0)?;
    let before = encode_documents(s.snapshot().ok_or("missing snapshot")?)?;
    edit(&mut s, request(narrow, wide))?;
    edit(&mut s, json!({"remove_width_changes":[TAPER]}))?;
    assert_eq!(encode_documents(s.snapshot().ok_or("missing snapshot")?)?, before);
    Ok(())
}

/// Only a width-change board selects /72; the old writer and decoder keep ordinary bytes.
#[test]
fn board_without_tapers_keeps_format() -> TestResult {
    let (mut s, narrow, wide) = fixture(0)?;
    let path = s.project().ok_or("missing project")?.board_document_path().ok_or("missing board path")?;
    let plain = encode_documents(s.snapshot().ok_or("missing snapshot")?)?;
    let mut data: Value = serde_json::from_slice(&plain[&path])?;
    assert_eq!(data["format"], CURRENT_BOARD_FORMAT);
    data["format"] = json!(WIDTH_CHANGE_BOARD_FORMAT);
    let mut wrong = plain.clone();
    wrong.insert(path.clone(), serde_json::to_vec(&data)?);
    assert!(decode_documents(&wrong).is_err());
    edit(&mut s, request(narrow, wide))?;
    let tapered = encode_documents(s.snapshot().ok_or("missing snapshot")?)?;
    let mut data: Value = serde_json::from_slice(&tapered[&path])?;
    assert_eq!(data["format"], WIDTH_CHANGE_BOARD_FORMAT);
    assert_eq!(encode_documents(decode_documents(&tapered)?)?, tapered);
    data["format"] = json!(CURRENT_BOARD_FORMAT);
    wrong.insert(path, serde_json::to_vec(&data)?);
    assert!(decode_documents(&wrong).is_err());
    Ok(())
}

/// Locked copper (track or via at the joint) must not be tapered and the refusal reports
/// its stable ID without any edit.
#[test]
fn taper_skips_locked_copper() -> TestResult {
    let (mut s, narrow, wide) = fixture(0)?;
    let board = view(&s).target.board;
    s.apply(crate::SET_COPPER_LOCKED, &json!({"board":board,"tracks":[narrow],"locked":true,"expected_revision":s.revision()}))?;
    let before = encode_documents(s.snapshot().ok_or("missing snapshot")?)?;
    let report = edit(&mut s, request(narrow, wide))?;
    assert_eq!(report["width_changes"]["locked"], json!({"count":1,"ids":[narrow]}));
    assert_eq!(report["width_changes"]["skipped"][0]["reason"], "locked");
    assert_eq!(encode_documents(s.snapshot().ok_or("missing snapshot")?)?, before);

    // Unlock the track, place a locked via at the shared joint, and confirm the via lock also blocks tapering.
    s.apply(crate::SET_COPPER_LOCKED, &json!({"board":board,"tracks":[narrow],"locked":false,"expected_revision":s.revision()}))?;
    let joint = Point { x_nm: 8_000_000, y_nm: 4_000_000 };
    s.apply(crate::ADD_VIA, &json!({"at":joint,"via_diameter_nm":700_000,"via_drill_nm":300_000,"expected_revision":s.revision()}))?;
    let via = view(&s).vias()[0].id;
    s.apply(crate::SET_COPPER_LOCKED, &json!({"board":board,"vias":[via],"locked":true,"expected_revision":s.revision()}))?;
    let before_via = encode_documents(s.snapshot().ok_or("missing snapshot")?)?;
    let report = edit(&mut s, request(narrow, wide))?;
    assert_eq!(report["width_changes"]["locked"], json!({"count":1,"ids":[via]}));
    assert_eq!(report["width_changes"]["skipped"][0]["reason"], "locked");
    assert_eq!(encode_documents(s.snapshot().ok_or("missing snapshot")?)?, before_via);
    Ok(())
}

/// Curved profiles, gentle bends (<= 10 degrees), and equal-width 90-degree bends classify accurately.
#[test]
fn taper_curved_gentle_bend_and_equal_width_classification() -> TestResult {
    // Curved taper on a straight joint has 18 boundary vertices, clean DRC, and exact Gerber parity.
    let (mut s, narrow, wide) = fixture(0)?;
    let report = edit(&mut s, json!({"add_width_changes":[{"id":TAPER,"track":narrow,"other_track":wide,"shape":"curved"}]}))?;
    assert_eq!(view(&s).teardrops().len(), 1, "{report}");
    assert_eq!(view(&s).teardrops()[0].width_change.map(|w| w.shape), Some(WidthChangeShape::Curved));
    let vertices = contour(&s)?;
    assert_eq!(vertices.len(), 18);
    assert_eq!(s.execute(crate::CHECK_DESIGN, &json!({}))?["design_check"]["total"], 0);
    let fabrication = view(&s).fabrication()?;
    let origin = fabrication.origin.at;
    let mut expected: Vec<_> = vertices.iter().map(|p| Point { x_nm: p.x_nm - origin.x_nm, y_nm: origin.y_nm - p.y_nm }).collect();
    expected.push(*expected.first().ok_or("empty curved taper polygon")?);
    assert_eq!(conductor_polygons(&read_gerber(&fabrication.files, TOP_COPPER)), [expected]);

    // Gentle bend (~7.1 degrees <= 10 degrees) is accepted and DRC-clean.
    let (mut s, narrow, wide) = fixture(500_000)?;
    let report = edit(&mut s, request(narrow, wide))?;
    assert_eq!(view(&s).teardrops().len(), 1, "{report}");
    assert_eq!(s.execute(crate::CHECK_DESIGN, &json!({}))?["design_check"]["total"], 0);

    // Equal-width 90-degree bend is classified as `no_taper`, not `angle_too_large`.
    let mut s = Session::default();
    s.apply("project.new", &json!({"create_board":true}))?;
    s.apply(crate::INITIALIZE_BOARD_SETUP, &json!({"copper_layers":2,"expected_revision":s.revision()}))?;
    outline(&mut s);
    let layer = copper_layers(&s)[0];
    let joint = Point { x_nm: 8_000_000, y_nm: 4_000_000 };
    let bend_points = [Point { x_nm: 4_000_000, ..joint }, joint, Point { y_nm: 8_000_000, ..joint }];
    s.apply(crate::ADD_TRACKS, &json!({"layer":layer,"width_nm":300_000,"points":bend_points,"expected_revision":s.revision()}))?;
    let tracks = view(&s).tracks();
    let (a, b) = (tracks[0].id, tracks[1].id);
    let report = edit(&mut s, json!({"add_width_changes":[{"id":TAPER,"track":a,"other_track":b}]}))?;
    assert_eq!(report["width_changes"]["skipped"][0]["reason"], "no_taper");
    assert!(view(&s).teardrops().is_empty());
    Ok(())
}

/// Format /72 coexists with T-junction teardrops and falls back cleanly to /70 and /59 on removal.
#[test]
fn format_72_coexists_with_junction_and_falls_back_cleanly() -> TestResult {
    let (mut s, narrow, wide) = fixture(0)?;
    let layer = copper_layers(&s)[0];
    let host_a = Point { x_nm: 3_000_000, y_nm: 10_000_000 };
    let host_b = Point { x_nm: 11_000_000, y_nm: 10_000_000 };
    let stem_a = Point { x_nm: 7_000_000, y_nm: 10_000_000 };
    let stem_b = Point { x_nm: 7_000_000, y_nm: 14_000_000 };
    s.apply(crate::ADD_TRACKS, &json!({"layer":layer,"width_nm":500_000,"points":[host_a, host_b],"expected_revision":s.revision()}))?;
    s.apply(crate::ADD_TRACKS, &json!({"layer":layer,"width_nm":250_000,"points":[stem_a, stem_b],"expected_revision":s.revision()}))?;
    let host = view(&s).tracks().iter().find(|t| t.start == host_a).ok_or("missing host")?.id;
    let stem = view(&s).tracks().iter().find(|t| t.start == stem_a).ok_or("missing stem")?.id;
    let junction = Record {
        id: SECOND_TAPER,
        via: None,
        host_track: Some(host),
        width_change: None,
        track: stem,
        parameters: Parameters { length: Length::Nanometres(500_000), max_length_nm: None, width_pct: 200, max_width_nm: None },
    };
    edit(&mut s, json!({"add_junctions":[junction],"add_width_changes":[{"id":TAPER,"track":narrow,"other_track":wide}]}))?;
    assert_eq!(view(&s).teardrops().len(), 2);

    let path = s.project().ok_or("missing project")?.board_document_path().ok_or("missing board path")?;
    let saved_72 = encode_documents(s.snapshot().ok_or("missing snapshot")?)?;
    let doc_72: Value = serde_json::from_slice(&saved_72[&path])?;
    assert_eq!(doc_72["format"], WIDTH_CHANGE_BOARD_FORMAT);
    assert_eq!(encode_documents(decode_documents(&saved_72)?)?, saved_72);

    edit(&mut s, json!({"remove_width_changes":[TAPER]}))?;
    let saved_70 = encode_documents(s.snapshot().ok_or("missing snapshot")?)?;
    let doc_70: Value = serde_json::from_slice(&saved_70[&path])?;
    assert_eq!(doc_70["format"], JUNCTION_TEARDROP_BOARD_FORMAT);
    assert_eq!(encode_documents(decode_documents(&saved_70)?)?, saved_70);

    edit(&mut s, json!({"remove":[SECOND_TAPER]}))?;
    let saved_59 = encode_documents(s.snapshot().ok_or("missing snapshot")?)?;
    let doc_59: Value = serde_json::from_slice(&saved_59[&path])?;
    assert_eq!(doc_59["format"], CURRENT_BOARD_FORMAT);
    Ok(())
}

/// Schema and runtime agree on `length_nm` normalization, null, and boundary validation.
#[test]
fn width_change_length_schema_and_runtime_parity() -> TestResult {
    let (mut s, narrow, wide) = fixture(0)?;
    let board = view(&s).target.board;
    for bad_length in [json!(0), json!(-1), json!(1_200_000.5), json!(MAX_CENTER_NM + 1), json!("1200000")] {
        let rev = s.revision();
        let entry = json!({"id": TAPER, "track": narrow, "other_track": wide, "length_nm": bad_length});
        let res = s.execute(
            EDIT_TEARDROPS,
            &json!({"board": board, "expected_revision": rev, "edits": {"add": [], "remove": [], "add_width_changes": [entry]}}),
        );
        assert!(matches!(res, Err(CommandError::InvalidParams(_))), "expected InvalidParams for length_nm={bad_length}, got {res:?}");
        assert_eq!(s.revision(), rev);
    }
    // Read-only sessions refuse width-change edits without mutating snapshot or revision.
    let mut reader = Session::with_scope(crate::SessionScope::ReadOnly);
    reader.open_snapshot(s.snapshot().ok_or("missing snapshot")?);
    let reader_rev = reader.revision();
    let entry = json!({"id": TAPER, "track": narrow, "other_track": wide});
    let read_only_err = reader.execute(
        EDIT_TEARDROPS,
        &json!({"board": board, "expected_revision": reader_rev, "edits": {"add": [], "remove": [], "add_width_changes": [entry]}}),
    );
    assert!(matches!(read_only_err, Err(CommandError::OutOfScope { .. })), "expected read-only refusal, got {read_only_err:?}");
    assert_eq!(reader.revision(), reader_rev);
    // `null` falls back to default length; integer-valued decimal `1200000.0` normalizes cleanly.
    let dry = s.execute(
        EDIT_TEARDROPS,
        &json!({
            "board": board,
            "expected_revision": s.revision(),
            "dry_run": true,
            "edits": {"add": [], "remove": [], "add_width_changes": [{"id": TAPER, "track": narrow, "other_track": wide, "length_nm": null}]}
        }),
    )?;
    assert_eq!(dry["teardrops"]["added"][0]["parameters"]["length"], json!({"nanometres": 1_200_000}));
    let applied = s.execute(
        EDIT_TEARDROPS,
        &json!({
            "board": board,
            "expected_revision": s.revision(),
            "edits": {"add": [], "remove": [], "add_width_changes": [{"id": TAPER, "track": narrow, "other_track": wide, "length_nm": 900_000.0}]}
        }),
    )?;
    assert_eq!(applied["teardrops"]["added"][0]["parameters"]["length"], json!({"nanometres": 900_000}));
    Ok(())
}
