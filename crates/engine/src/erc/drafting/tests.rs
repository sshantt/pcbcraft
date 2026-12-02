use super::*;
use crate::{
    DRAW_WIRE, MOVE_SYMBOL, PLACE_SYMBOL, SET_SYMBOL_FIELDS, Session,
    erc::{OFF_GRID, OUTSIDE_SHEET, REPORT, RUN, run},
    hierarchy::{ADD_LABEL, CREATE_CHILD},
    net_labels, no_connect,
    persistence::encode_documents,
    schematic::fields::{Layout, Layouts},
    sheet_text,
    sheets::page::{SET_PAGE, SET_TEMPLATE},
};
use serde_json::json;
use std::sync::Arc;

fn new_session() -> Session {
    let mut s = Session::default();
    s.apply("project.new", &json!({})).unwrap();
    s
}

/// Done test:
/// - A wire end 0.5 grid off a pin end yields one `off_grid` warning and no electrical connection.
/// - A part moved outside the sheet frame yields one `outside_sheet` warning.
/// - Purely graphical text (symbol field layouts, net-label text layout and free sheet text)
///   moved off-grid or outside the sheet frame yields zero drafting warnings.
#[test]
fn done_test_off_grid_wire_end_outside_sheet_part_and_off_grid_graphical_text() {
    let mut s = new_session();
    let root = s.project().unwrap().sheet_target();

    // Place R1 on-grid inside the default A4 landscape frame.
    s.apply(PLACE_SYMBOL, &json!({"definition": "resistor", "x_nm": 0, "y_nm": 0, "expected_revision": s.revision()})).unwrap();
    let r1 = s.project().unwrap().symbols()[0].clone();
    let pin1 = r1.terminals()[0];
    let pin1_at = r1.pins()[0];

    // Draw a horizontal wire whose right end stops 0.5 grid (635_000 nm) short of pin 1.
    let half_grid = GRID_NM / 2;
    let off_end = Point { x_nm: pin1_at.x_nm - half_grid, y_nm: pin1_at.y_nm };
    let on_start = Point { x_nm: pin1_at.x_nm - 10 * GRID_NM, y_nm: pin1_at.y_nm };
    s.apply(DRAW_WIRE, &json!({"from": on_start, "to": off_end, "bends": [], "expected_revision": s.revision()})).unwrap();

    // Verify no electrical connection was made to pin 1.
    assert!(s.project().unwrap().connectivity().net_index_for(pin1).is_none());

    // Place R2 on-grid inside the frame, then move it outside the frame (still on-grid).
    s.apply(PLACE_SYMBOL, &json!({"definition": "resistor", "x_nm": 20 * GRID_NM, "y_nm": 0, "expected_revision": s.revision()})).unwrap();
    let r2_id = s.project().unwrap().symbols()[1].id();
    let outside_pos = Point { x_nm: 200 * GRID_NM, y_nm: 0 };
    s.apply(MOVE_SYMBOL, &json!({"symbol": r2_id, "x_nm": outside_pos.x_nm, "y_nm": outside_pos.y_nm, "expected_revision": s.revision()})).unwrap();

    // Move purely graphical text off-grid AND outside the sheet frame:
    // 1. R1's reference and value field layouts.
    let layouts = Layouts::from([
        ("reference".into(), Layout { offset: Some(Point { x_nm: half_grid, y_nm: -half_grid }), ..Layout::default() }),
        ("value".into(), Layout { offset: Some(Point { x_nm: 300 * GRID_NM + half_grid, y_nm: 0 }), ..Layout::default() }),
    ]);
    s.apply(
        SET_SYMBOL_FIELDS,
        &json!({"symbol": r1.id(), "reference": "R1", "value": "1k", "field_layout": layouts, "expected_revision": s.revision()}),
    )
    .unwrap();
    // 2. An on-grid, inside-frame net label whose purely graphical text layout is off-grid and outside-frame.
    let label_text = Layout { offset: Some(Point { x_nm: 300 * GRID_NM + half_grid, y_nm: half_grid }), ..Layout::default() };
    s.apply(
        net_labels::ADD,
        &json!({"name": "SIG", "style": "local", "x_nm": 0, "y_nm": 10 * GRID_NM, "text": label_text, "expected_revision": s.revision()}),
    )
    .unwrap();
    // 3. A free graphical sheet text note placed both off-grid and outside the sheet frame.
    s.apply(sheet_text::ADD, &json!({"text": "NOTE", "x_nm": 300 * GRID_NM + half_grid, "y_nm": half_grid, "expected_revision": s.revision()}))
        .unwrap();

    let report = run(s.project().unwrap(), s.revision());

    let off_grid = report.drafting(OFF_GRID.id).unwrap();
    assert_eq!(off_grid.total_findings, 1);
    assert!(!off_grid.truncated);
    assert_eq!(off_grid.findings.len(), 1);
    let f_grid = &off_grid.findings[0];
    assert_eq!(f_grid.rule, "off_grid");
    assert_eq!(f_grid.severity, "warning");
    assert_eq!(f_grid.object_kind, ObjectKind::Junction);
    assert!(f_grid.object.starts_with("junction-"));
    assert_eq!(f_grid.key, format!("off_grid/{}", f_grid.object));
    assert_eq!(f_grid.sheet, root);
    assert_eq!(f_grid.at, off_end);

    let outside = report.drafting(OUTSIDE_SHEET.id).unwrap();
    assert_eq!(outside.total_findings, 1);
    assert!(!outside.truncated);
    assert_eq!(outside.findings.len(), 1);
    let f_out = &outside.findings[0];
    assert_eq!(f_out.rule, "outside_sheet");
    assert_eq!(f_out.severity, "warning");
    assert_eq!(f_out.object_kind, ObjectKind::Symbol);
    assert_eq!(f_out.object, r2_id);
    assert_eq!(f_out.key, format!("outside_sheet/{r2_id}"));
    assert_eq!(f_out.sheet, root);
    assert_eq!(f_out.at, outside_pos);
}

/// Every electrical object kind (symbol, junction/wire end, wire bend, net label, hierarchical
/// label, sheet symbol) is checked for `off_grid`, while on-grid counterparts produce nothing.
#[test]
fn off_grid_checks_every_electrical_object_kind_and_ignores_on_grid() {
    let mut s = new_session();
    let root = s.project().unwrap().sheet_target();
    let half = GRID_NM / 2;

    // 1. On-grid symbol vs off-grid symbol.
    s.apply(PLACE_SYMBOL, &json!({"definition": "resistor", "x_nm": 0, "y_nm": 0, "expected_revision": s.revision()})).unwrap();
    s.apply(PLACE_SYMBOL, &json!({"definition": "resistor", "x_nm": half, "y_nm": 10 * GRID_NM, "expected_revision": s.revision()})).unwrap();
    let off_symbol = s.project().unwrap().symbols()[1].id();

    // 2. Wire with an off-grid free end (junction) and an on-grid start.
    let off_end = Point { x_nm: 10 * GRID_NM + half, y_nm: -10 * GRID_NM };
    s.apply(DRAW_WIRE, &json!({"from": {"x_nm": 0, "y_nm": -10 * GRID_NM}, "to": off_end, "bends": [], "expected_revision": s.revision()})).unwrap();

    // 3. Wire with on-grid endpoints and an off-grid authored bend.
    let bend_a = Point { x_nm: -20 * GRID_NM, y_nm: -20 * GRID_NM + half };
    let bend_b = Point { x_nm: -10 * GRID_NM, y_nm: -20 * GRID_NM + half };
    s.apply(
        DRAW_WIRE,
        &json!({
            "from": {"x_nm": -20 * GRID_NM, "y_nm": -10 * GRID_NM},
            "to": {"x_nm": -10 * GRID_NM, "y_nm": -10 * GRID_NM},
            "bends": [bend_a, bend_b],
            "expected_revision": s.revision()
        }),
    )
    .unwrap();
    let bent_wire = s.project().unwrap().wires()[1].id();

    // 4. Off-grid net label (plus an on-grid net label).
    s.apply(net_labels::ADD, &json!({"name": "ON_GRID", "style": "local", "x_nm": 0, "y_nm": 20 * GRID_NM, "expected_revision": s.revision()}))
        .unwrap();
    s.apply(
        net_labels::ADD,
        &json!({"name": "OFF_GRID", "style": "local", "x_nm": 10 * GRID_NM, "y_nm": 20 * GRID_NM + half, "expected_revision": s.revision()}),
    )
    .unwrap();
    let off_net_label = s.project().unwrap().net_labels()[1].object_id();

    // 5. Off-grid sheet symbol and off-grid hierarchical label on child sheet.
    s.apply(
        CREATE_CHILD,
        &json!({"sheet": root.id(), "name": "Child", "x_nm": 20 * GRID_NM + half, "y_nm": 20 * GRID_NM, "expected_revision": s.revision()}),
    )
    .unwrap();
    let child = s.project().unwrap().sheets().nth(1).unwrap().target;
    let off_sheet_sym = format!("sheet-symbol-{}", s.project().unwrap().subsheets[0].id);
    s.apply(
        ADD_LABEL,
        &json!({"sheet": child.id(), "name": "PORT", "direction": "input", "x_nm": 0, "y_nm": half, "expected_revision": s.revision()}),
    )
    .unwrap();
    let off_hlabel = format!("label-{}", s.project().unwrap().for_sheet(child).unwrap().labels[0].id);

    let report = run(s.project().unwrap(), s.revision());
    let off = report.drafting(OFF_GRID.id).unwrap();
    assert_eq!(off.total_findings, 6);
    assert_eq!(
        off.findings.iter().map(|f| (f.object_kind, f.object.as_str())).collect::<Vec<_>>(),
        vec![
            (ObjectKind::Symbol, off_symbol.as_str()),
            (ObjectKind::Junction, off.findings[1].object.as_str()),
            (ObjectKind::Wire, bent_wire.as_str()),
            (ObjectKind::NetLabel, off_net_label.as_str()),
            (ObjectKind::SheetSymbol, off_sheet_sym.as_str()),
            (ObjectKind::HierarchicalLabel, off_hlabel.as_str()),
        ]
    );
    assert_eq!(off.findings[1].at, off_end);
    assert_eq!(off.findings[2].at, bend_a);
    assert_eq!(off.findings[5].sheet, child);
    assert!(off.findings.iter().all(|f| f.severity == "warning"));
}

/// Every electrical object kind is checked against the sheet's frame bounds, and changing the
/// sheet's template (Default 10 mm inset vs plain 5 mm border) or paper size updates the result.
#[test]
fn outside_sheet_checks_every_electrical_object_kind_and_tracks_frame_changes() {
    let mut s = new_session();
    let root = s.project().unwrap().sheet_target();
    let [min, max] = s.project().unwrap().page().unwrap().frame_bounds();

    // Place a net label in the zone band: outside Default template's 10 mm inner border,
    // but inside the 5 mm plain border.
    let in_zone_band = Point { x_nm: (max.x_nm / GRID_NM + 2) * GRID_NM, y_nm: 0 };
    assert!(in_zone_band.x_nm > max.x_nm);
    let [_, plain_max] = s.project().unwrap().page().unwrap().border_corners();
    assert!(in_zone_band.x_nm < plain_max.x_nm);

    s.apply(
        net_labels::ADD,
        &json!({"name": "BAND", "style": "local", "x_nm": in_zone_band.x_nm, "y_nm": in_zone_band.y_nm, "expected_revision": s.revision()}),
    )
    .unwrap();
    assert_eq!(run(s.project().unwrap(), s.revision()).drafting(OUTSIDE_SHEET.id).unwrap().total_findings, 1);

    // Switching to plain border (no template) brings the label inside the 5 mm border.
    s.apply(SET_TEMPLATE, &json!({"sheet": root.id(), "template": null, "expected_revision": s.revision()})).unwrap();
    assert_eq!(run(s.project().unwrap(), s.revision()).drafting(OUTSIDE_SHEET.id).unwrap().total_findings, 0);

    // Place a symbol well outside A4 landscape, then enlarge paper to A3 to clear the warning.
    let far_x = (max.x_nm / GRID_NM + 30) * GRID_NM;
    s.apply(PLACE_SYMBOL, &json!({"definition": "resistor", "x_nm": far_x, "y_nm": 0, "expected_revision": s.revision()})).unwrap();
    assert_eq!(run(s.project().unwrap(), s.revision()).drafting(OUTSIDE_SHEET.id).unwrap().total_findings, 1);

    s.apply(SET_PAGE, &json!({"sheet": root.id(), "paper": "a3", "orientation": "landscape", "expected_revision": s.revision()})).unwrap();
    assert_eq!(run(s.project().unwrap(), s.revision()).drafting(OUTSIDE_SHEET.id).unwrap().total_findings, 0);

    // Place a wire bend and a net label beyond the left edge of A3 (at min.x_nm - 100 * GRID_NM).
    let way_left = (min.x_nm / GRID_NM - 100) * GRID_NM;
    s.apply(net_labels::ADD, &json!({"name": "OUT", "style": "local", "x_nm": way_left, "y_nm": 20 * GRID_NM, "expected_revision": s.revision()}))
        .unwrap();
    s.apply(
        DRAW_WIRE,
        &json!({
            "from": {"x_nm": 0, "y_nm": 0},
            "to": {"x_nm": 0, "y_nm": 10 * GRID_NM},
            "bends": [{"x_nm": way_left, "y_nm": 0}, {"x_nm": way_left, "y_nm": 10 * GRID_NM}],
            "expected_revision": s.revision()
        }),
    )
    .unwrap();
    // Also place a child sheet symbol whose right edge extends past A3's right border.
    let [_, a3_max] = s.project().unwrap().page().unwrap().frame_bounds();
    let near_right = (a3_max.x_nm / GRID_NM - 2) * GRID_NM;
    s.apply(CREATE_CHILD, &json!({"sheet": root.id(), "name": "Sub", "x_nm": near_right, "y_nm": 0, "expected_revision": s.revision()})).unwrap();

    let outside = run(s.project().unwrap(), s.revision()).drafting(OUTSIDE_SHEET.id).unwrap().clone();
    assert_eq!(outside.total_findings, 3);
    assert_eq!(
        outside.findings.iter().map(|f| f.object_kind).collect::<Vec<_>>(),
        vec![ObjectKind::Wire, ObjectKind::NetLabel, ObjectKind::SheetSymbol]
    );
}

/// Intentional no-connect markers never hide `off_grid` or `outside_sheet` warnings.
#[test]
fn no_connect_markers_never_hide_drafting_warnings() {
    let mut s = new_session();
    let half = GRID_NM / 2;

    // Off-grid wire end marked with a no-connect X.
    let off_end = Point { x_nm: 10 * GRID_NM + half, y_nm: 0 };
    s.apply(DRAW_WIRE, &json!({"from": {"x_nm": 0, "y_nm": 0}, "to": off_end, "bends": [], "expected_revision": s.revision()})).unwrap();
    let end_target = s.project().unwrap().wire_end_targets().find(|(_, at)| *at == off_end).unwrap().0;
    s.apply(no_connect::SET, &json!({"target": end_target, "marked": true, "expected_revision": s.revision()})).unwrap();

    // Outside-sheet resistor with both pins marked no-connect.
    s.apply(PLACE_SYMBOL, &json!({"definition": "resistor", "x_nm": 200 * GRID_NM, "y_nm": 0, "expected_revision": s.revision()})).unwrap();
    let r1 = s.project().unwrap().symbols()[0].clone();
    for pin in ["1", "2"] {
        s.apply(no_connect::SET, &json!({"target": {"part": r1.component_id(), "terminal": pin}, "marked": true, "expected_revision": s.revision()}))
            .unwrap();
    }

    let report = run(s.project().unwrap(), s.revision());
    // Unconnected pins on R1 are suppressed by their markers, and the marked wire end is not dangling.
    assert_eq!(report.no_connect().unwrap().findings.len(), 0);
    assert_eq!(report.no_connect().unwrap().wire_findings.len(), 1, "only the unmarked start end is dangling");
    // Drafting warnings remain unaffected by the markers.
    assert_eq!(report.drafting(OFF_GRID.id).unwrap().total_findings, 1);
    assert_eq!(report.drafting(OUTSIDE_SHEET.id).unwrap().total_findings, 1);
}

/// Running ERC with drafting findings is read-only, deterministic across runs, covers every
/// sheet, and leaves `schematic.check_no_connects` unchanged.
#[test]
fn drafting_rules_are_multi_sheet_read_only_deterministic_and_keep_check_no_connects_unchanged() {
    let mut s = new_session();
    s.apply(crate::sheets::CREATE_SHEET, &json!({"name": "Second", "expected_revision": s.revision()})).unwrap();
    let sheets = s.project().unwrap().sheets().map(|info| info.target).collect::<Vec<_>>();
    let second = sheets[1];

    s.apply(
        PLACE_SYMBOL,
        &json!({"sheet": second.id(), "definition": "resistor", "x_nm": 200 * GRID_NM + GRID_NM / 2, "y_nm": 0, "expected_revision": s.revision()}),
    )
    .unwrap();

    let before = s.snapshot().unwrap();
    let bytes = encode_documents(before.clone()).unwrap();
    let inspected = s.inspect();
    let revision = s.revision();

    let first = serde_json::to_vec(&s.execute(RUN, &json!({})).unwrap()).unwrap();
    let second_run = serde_json::to_vec(&s.execute(RUN, &json!({})).unwrap()).unwrap();
    assert_eq!(first, second_run);
    assert_eq!(s.revision(), revision);
    assert!(Arc::ptr_eq(&before, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), bytes);
    assert_eq!(s.inspect(), inspected);

    let reply = s.execute(REPORT, &json!({})).unwrap();
    assert_eq!(reply["status"], "current");
    assert_eq!(reply["erc_report"]["total_findings"], 4, "2 unconnected pins + 1 off_grid + 1 outside_sheet");
    let rules = reply["erc_report"]["rules"].as_array().unwrap();
    for id in [OFF_GRID.id, OUTSIDE_SHEET.id] {
        let rule = rules.iter().find(|rule| rule["rule"] == id).unwrap();
        assert_eq!(rule["total_findings"], 1);
    }

    let (kept, _) = s.erc_report().unwrap();
    assert_eq!(kept.drafting(OFF_GRID.id).unwrap().findings[0].sheet, second);
    assert_eq!(kept.drafting(OUTSIDE_SHEET.id).unwrap().findings[0].sheet, second);

    let focused = s.execute(no_connect::CHECK, &json!({})).unwrap();
    assert_eq!(focused["no_connect_check"]["total_findings"], 2);
}

/// Drafting reports keep exact totals when findings exceed the 256-entry detailed cap.
#[test]
fn drafting_reports_bound_detailed_findings_with_exact_totals() {
    let mut s = new_session();
    let half = GRID_NM / 2;
    let total = MAX_FINDINGS + 4;
    for index in 0..total {
        let x = (index as i64 % 20) * 12 * GRID_NM + half;
        let y = (index as i64 / 20) * 12 * GRID_NM;
        s.apply(PLACE_SYMBOL, &json!({"definition": "resistor", "x_nm": x, "y_nm": y, "expected_revision": s.revision()})).unwrap();
    }
    let report = run(s.project().unwrap(), s.revision());
    let off = report.drafting(OFF_GRID.id).unwrap();
    assert_eq!(off.total_findings, total);
    assert_eq!(off.findings.len(), MAX_FINDINGS);
    assert!(off.truncated);
    let rule = report.rules.iter().find(|rule| rule.rule == OFF_GRID.id).unwrap();
    assert!(rule.truncated);
    assert_eq!(rule.total_findings, total);
}

/// Cooperative single-record `ErcJob` stepping matches synchronous `erc::run` byte-for-byte
/// across all drafting object kinds, negative coordinates, inclusive frame edges and child sheets.
#[test]
fn drafting_cooperative_batches_match_synchronous_run_and_edge_cases() {
    let mut s = new_session();
    let root = s.project().unwrap().sheet_target();
    let [min, max] = s.project().unwrap().page().unwrap().frame_bounds();
    let half = GRID_NM / 2;

    // Negative on-grid vs negative off-grid coordinates, plus exact frame boundary (inclusive).
    s.apply(net_labels::ADD, &json!({"name": "NEG_ON", "style": "local", "x_nm": -GRID_NM, "y_nm": -2 * GRID_NM, "expected_revision": s.revision()}))
        .unwrap();
    s.apply(net_labels::ADD, &json!({"name": "NEG_OFF", "style": "local", "x_nm": -half, "y_nm": 0, "expected_revision": s.revision()})).unwrap();
    s.apply(net_labels::ADD, &json!({"name": "ON_EDGE", "style": "local", "x_nm": min.x_nm, "y_nm": max.y_nm, "expected_revision": s.revision()}))
        .unwrap();
    s.apply(
        net_labels::ADD,
        &json!({"name": "PAST_EDGE", "style": "local", "x_nm": max.x_nm + 1, "y_nm": max.y_nm, "expected_revision": s.revision()}),
    )
    .unwrap();
    s.apply(CREATE_CHILD, &json!({"sheet": root.id(), "name": "Sub", "x_nm": 20 * GRID_NM + half, "y_nm": 0, "expected_revision": s.revision()}))
        .unwrap();
    let child = s.project().unwrap().sheets().nth(1).unwrap().target;
    s.apply(
        ADD_LABEL,
        &json!({"sheet": child.id(), "name": "IO", "direction": "input", "x_nm": 0, "y_nm": -half, "expected_revision": s.revision()}),
    )
    .unwrap();

    let sync = run(s.project().unwrap(), s.revision());
    let mut job = s.prepare_erc(&json!({})).unwrap();
    let mut steps = 0usize;
    while !job.step(1) {
        steps += 1;
    }
    assert!(steps > 10, "cooperative drafting evaluation must yield across individual records");
    let batched = job.take_report().unwrap();
    assert_eq!(serde_json::to_vec(&batched).unwrap(), serde_json::to_vec(&sync).unwrap());

    let outside = batched.drafting(OUTSIDE_SHEET.id).unwrap();
    assert_eq!(outside.total_findings, 1, "exact frame edge counts as inside; +1 nm past edge is outside");
    assert_eq!(outside.findings[0].at, Point { x_nm: max.x_nm + 1, y_nm: max.y_nm });

    let off = batched.drafting(OFF_GRID.id).unwrap();
    assert_eq!(off.total_findings, 5, "NEG_OFF, ON_EDGE, PAST_EDGE, Sub, and child IO are off-grid; NEG_ON is on-grid");
}
