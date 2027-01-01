#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::{
    DRAW_WIRE, PLACE_SYMBOL, Session, erc,
    hierarchy::{ADD_LABEL, CREATE_CHILD},
    library, net_labels,
    schematic::{GRID_NM as G, Terminal},
};
use serde_json::{Value, json};
use std::sync::Arc;

/// Apply a revision-checked command on the session.
fn apply(s: &mut Session, command: &str, mut params: Value) {
    params["expected_revision"] = json!(s.revision());
    s.apply(command, &params).unwrap();
}

/// A new in-memory project, through the production command path.
fn session() -> Session {
    let mut s = Session::default();
    s.apply("project.new", &json!({})).unwrap();
    s
}

/// Place a starter resistor on `sheet` and return its two terminals.
fn resistor(s: &mut Session, sheet: SheetTarget, x_nm: i64, y_nm: i64) -> [Terminal; 2] {
    apply(s, PLACE_SYMBOL, json!({"sheet": sheet.id(), "definition": "resistor", "x_nm": x_nm, "y_nm": y_nm}));
    let terminals = s.project().unwrap().for_sheet(sheet).unwrap().symbols().last().unwrap().terminals();
    [terminals[0], terminals[1]]
}

/// Place a bundled power symbol, such as `3v3` or `5v`, and return its symbol ID and terminal.
fn power(s: &mut Session, sheet: SheetTarget, id: &str, at: Point) -> (String, Terminal) {
    let definition = s.libraries().latest_symbol("power", id).unwrap();
    let digest = library::sources::symbol_digest(&definition).unwrap();
    apply(
        s,
        PLACE_SYMBOL,
        json!({"sheet": sheet.id(), "library": "power", "definition": id, "definition_revision": definition.revision(),
            "definition_digest": digest, "x_nm": at.x_nm, "y_nm": at.y_nm}),
    );
    let project = s.project().unwrap().for_sheet(sheet).unwrap();
    let symbol = project.symbols().last().unwrap();
    (symbol.id(), symbol.terminals()[0])
}

/// Place a local or global label on a pin and return its object ID.
fn label(s: &mut Session, sheet: SheetTarget, name: &str, style: &str, pin: Terminal) -> String {
    let at = at(s, sheet, pin);
    apply(s, net_labels::ADD, json!({"sheet": sheet.id(), "name": name, "style": style, "x_nm": at.x_nm, "y_nm": at.y_nm}));
    s.project().unwrap().for_sheet(sheet).unwrap().net_labels().last().unwrap().object_id()
}

/// Where a terminal is drawn on its sheet.
fn at(s: &Session, sheet: SheetTarget, terminal: Terminal) -> Point {
    s.project().unwrap().for_sheet(sheet).unwrap().terminal_position(terminal).unwrap()
}

/// Draw one wire between two endpoints, with an elbow when they are not aligned.
fn wire(s: &mut Session, sheet: SheetTarget, from: WireEndpoint, to: WireEndpoint) {
    let view = s.project().unwrap().for_sheet(sheet).unwrap();
    let (a, b) = (view.endpoint_position(from).unwrap(), view.endpoint_position(to).unwrap());
    let bends = if a.x_nm != b.x_nm && a.y_nm != b.y_nm { vec![Point { x_nm: a.x_nm, y_nm: b.y_nm }] } else { vec![] };
    apply(s, DRAW_WIRE, json!({"sheet": sheet.id(), "from": from.inspect(), "to": to.inspect(), "bends": bends, "auto_heal": false}));
}

/// This rule's entry in a full run, which applies the project's waivers.
fn ran(s: &Session) -> erc::Report {
    erc::run(s.project().unwrap(), s.revision())
}

/// Two power symbols with different names wired together give one error that names both and
/// points at both symbols. The run leaves the project unchanged.
#[test]
fn two_power_symbols_wired_together_are_one_error() {
    let mut s = session();
    let sheet = s.project().unwrap().sheet_target();
    let (low, low_pin) = power(&mut s, sheet, "3v3", Point { x_nm: 0, y_nm: 0 });
    let (high, high_pin) = power(&mut s, sheet, "5v", Point { x_nm: 20 * G, y_nm: 0 });
    assert_eq!(check(s.project().unwrap(), s.revision()).total_findings, 0, "separate rails have one name each");
    wire(&mut s, sheet, WireEndpoint::Terminal(low_pin), WireEndpoint::Terminal(high_pin));

    let before = s.snapshot().unwrap();
    let report = check(s.project().unwrap(), s.revision());
    assert!(Arc::ptr_eq(&before, &s.snapshot().unwrap()));
    assert_eq!((report.total_findings, report.total_errors, report.truncated), (1, 1, false));
    let finding = &report.findings[0];
    assert_eq!(finding.rule, RULE_ID);
    assert_eq!(finding.severity, "error");
    assert_eq!(finding.names, ["+3V3", "+5V"]);
    assert_eq!(finding.power_names, ["+3V3", "+5V"]);
    assert!(finding.key.starts_with("multiple_net_names/"), "{}", finding.key);
    let anchors: Vec<_> = finding.anchors.iter().map(|anchor| (anchor.kind, anchor.name.as_str(), anchor.object.as_str(), anchor.sheet)).collect();
    assert_eq!(anchors, [(AnchorKind::Power, "+3V3", low.as_str(), sheet), (AnchorKind::Power, "+5V", high.as_str(), sheet)]);
    assert_eq!((finding.total_anchors, finding.anchors_truncated), (2, false));

    let run = ran(&s);
    let entry = run.rules.iter().find(|rule| rule.rule == RULE_ID).unwrap();
    assert_eq!((entry.total_findings, entry.result.total_errors()), (1, 1));
    assert_eq!(serde_json::to_vec(&run).unwrap(), serde_json::to_vec(&ran(&s)).unwrap(), "runs are deterministic");
}

/// A local and a global label with the same name are one name. A second name on the wire is a
/// warning, since no two power names meet.
#[test]
fn two_local_labels_on_one_wire_are_a_warning() {
    let mut s = session();
    let sheet = s.project().unwrap().sheet_target();
    let [_, left] = resistor(&mut s, sheet, 0, 0);
    let [right, _] = resistor(&mut s, sheet, 20 * G, 0);
    wire(&mut s, sheet, WireEndpoint::Terminal(left), WireEndpoint::Terminal(right));
    let first = label(&mut s, sheet, "SIG_A", "local", left);
    label(&mut s, sheet, "SIG_A", "global", right);
    assert_eq!(check(s.project().unwrap(), s.revision()).total_findings, 0, "one name, spelled by two labels");

    let second = label(&mut s, sheet, "SIG_B", "local", right);
    let report = check(s.project().unwrap(), s.revision());
    assert_eq!((report.total_findings, report.total_errors), (1, 0));
    let finding = &report.findings[0];
    assert_eq!(finding.severity, "warning");
    assert_eq!(finding.names, ["SIG_A", "SIG_B"]);
    assert!(finding.power_names.is_empty());
    assert_eq!(finding.total_anchors, 3);
    // Anchors of one name on one sheet list global labels before local ones.
    assert_eq!(finding.anchors[0].kind, AnchorKind::GlobalLabel);
    assert_eq!((finding.anchors[1].kind, finding.anchors[1].object.as_str()), (AnchorKind::LocalLabel, first.as_str()));
    assert_eq!((finding.anchors[2].kind, finding.anchors[2].object.as_str()), (AnchorKind::LocalLabel, second.as_str()));
}

/// A net that only changes its name across a hierarchical connection is clean: a local label in the
/// parent and another in the child each name the net on their own sheet only. Power names still
/// conflict across the hierarchy, together with the local labels their own sheet wires to them.
#[test]
fn hierarchical_connection_under_another_name_is_clean_but_power_names_still_meet() {
    let mut s = session();
    let parent = s.project().unwrap().sheet_target();
    // The parent's right pin and the child's left pin face the sheet pin and the port.
    let [_, outer] = resistor(&mut s, parent, 0, 0);
    apply(&mut s, CREATE_CHILD, json!({"sheet": parent.id(), "name": "Child", "x_nm": 38_100_000, "y_nm": 0}));
    let child = s.project().unwrap().sheets().nth(1).unwrap().target;
    apply(&mut s, ADD_LABEL, json!({"sheet": child.id(), "name": "SIG", "direction": "input", "x_nm": 0, "y_nm": 0}));
    let port = s.project().unwrap().for_sheet(child).unwrap().hierarchical_labels()[0].id;
    wire(&mut s, parent, WireEndpoint::Terminal(outer), WireEndpoint::SheetPin(port));
    let [inner, _] = resistor(&mut s, child, 25_400_000, 0);
    wire(&mut s, child, WireEndpoint::Label(port), WireEndpoint::Terminal(inner));
    label(&mut s, parent, "PARENT_SIG", "local", outer);
    label(&mut s, child, "CHILD_SIG", "local", inner);

    let project = s.project().unwrap();
    let graph = project.borrowed_electrical_connectivity();
    let net = graph.net_index_for(outer).unwrap();
    assert_eq!(graph.net_index_for(inner), Some(net), "the hierarchy joins both resistors");
    assert_eq!(graph.net_names(net), ["CHILD_SIG", "PARENT_SIG", "SIG"]);
    assert_eq!(check(project, s.revision()).total_findings, 0, "hierarchical renaming is not a conflict");

    let (outer_at, inner_at) = (at(&s, parent, outer), at(&s, child, inner));
    power(&mut s, parent, "5v", outer_at);
    power(&mut s, child, "12v", inner_at);
    let report = check(s.project().unwrap(), s.revision());
    assert_eq!((report.total_findings, report.total_errors), (1, 1));
    let finding = &report.findings[0];
    assert_eq!(finding.severity, "error");
    assert_eq!(finding.power_names, ["+12V", "+5V"]);
    assert_eq!(finding.names, ["+12V", "+5V", "CHILD_SIG", "PARENT_SIG"], "the hierarchical label is not a name");
    let sheets: Vec<_> = finding.anchors.iter().map(|anchor| (anchor.name.as_str(), anchor.sheet)).collect();
    assert_eq!(sheets, [("+12V", child), ("+5V", parent), ("CHILD_SIG", child), ("PARENT_SIG", parent)]);
}

/// A waiver accepts the finding while its names stay the same, even when other parts change, and
/// goes stale when a third name joins the net.
#[test]
fn waiver_holds_until_another_name_joins_the_net() {
    let mut s = session();
    let sheet = s.project().unwrap().sheet_target();
    let [_, left] = resistor(&mut s, sheet, 0, 0);
    let [right, _] = resistor(&mut s, sheet, 20 * G, 0);
    wire(&mut s, sheet, WireEndpoint::Terminal(left), WireEndpoint::Terminal(right));
    label(&mut s, sheet, "SIG_A", "local", left);
    label(&mut s, sheet, "SIG_B", "local", right);
    let key = ran(&s).multiple_net_names().unwrap().findings[0].key.clone();
    apply(&mut s, erc::waivers::WAIVE, json!({"finding": {"key": key}, "reason": "Renamed on purpose"}));

    let waived = ran(&s);
    assert_eq!(waived.multiple_net_names().unwrap().total_findings, 0);
    assert!(waived.stale_waivers.is_empty());
    assert!(matches!(&waived.waived[..], [entry] if matches!(&entry.finding, erc::waivers::Finding::MultipleNetNames(found) if found.key == key)));

    resistor(&mut s, sheet, 0, 20 * G);
    let unrelated = ran(&s);
    assert_eq!((unrelated.multiple_net_names().unwrap().total_findings, unrelated.waived.len()), (0, 1));
    assert!(unrelated.stale_waivers.is_empty());

    label(&mut s, sheet, "SIG_C", "local", right);
    let changed = ran(&s);
    let report = changed.multiple_net_names().unwrap();
    assert_eq!(report.total_findings, 1);
    assert_eq!(report.findings[0].names, ["SIG_A", "SIG_B", "SIG_C"]);
    assert!(changed.waived.is_empty());
    assert_eq!(changed.stale_waivers.len(), 1);
    assert_eq!(changed.stale_waivers[0].status, erc::waivers::Stale::Changed);
    assert_eq!(check(s.project().unwrap(), s.revision()).total_findings, 1, "the rule alone ignores waivers");
}

/// A waived conflict goes stale when a name that does not itself conflict joins the net through
/// the hierarchy, although the listed conflicting names stay the same.
#[test]
fn waiver_goes_stale_when_a_non_conflicting_name_joins_the_net() {
    let mut s = session();
    let parent = s.project().unwrap().sheet_target();
    let [_, outer] = resistor(&mut s, parent, 0, 0);
    apply(&mut s, CREATE_CHILD, json!({"sheet": parent.id(), "name": "Child", "x_nm": 38_100_000, "y_nm": 0}));
    let child = s.project().unwrap().sheets().nth(1).unwrap().target;
    apply(&mut s, ADD_LABEL, json!({"sheet": child.id(), "name": "SIG", "direction": "input", "x_nm": 0, "y_nm": 0}));
    let port = s.project().unwrap().for_sheet(child).unwrap().hierarchical_labels()[0].id;
    wire(&mut s, parent, WireEndpoint::Terminal(outer), WireEndpoint::SheetPin(port));
    let [inner, _] = resistor(&mut s, child, 25_400_000, 0);
    wire(&mut s, child, WireEndpoint::Label(port), WireEndpoint::Terminal(inner));
    label(&mut s, parent, "PARENT_A", "local", outer);
    label(&mut s, parent, "PARENT_B", "local", outer);
    let key = ran(&s).multiple_net_names().unwrap().findings[0].key.clone();
    apply(&mut s, erc::waivers::WAIVE, json!({"finding": {"key": key}, "reason": "Renamed on purpose"}));
    assert!(ran(&s).stale_waivers.is_empty());

    label(&mut s, child, "CHILD_SIG", "local", inner);
    let changed = ran(&s);
    let report = changed.multiple_net_names().unwrap();
    assert_eq!(report.total_findings, 1);
    assert_eq!(report.findings[0].names, ["PARENT_A", "PARENT_B"], "the child name does not conflict");
    assert_eq!(changed.stale_waivers.len(), 1);
    assert_eq!(changed.stale_waivers[0].status, erc::waivers::Stale::Changed);
}

/// Two local labels (`SDA` and `I2C_DATA`) on one wire produce one warning listing both names,
/// both positions, the resolved display name `I2C_DATA`, and the resolution rule.
#[test]
fn sda_and_i2c_data_report_resolved_name_and_resolution_rule() {
    let mut s = session();
    let sheet = s.project().unwrap().sheet_target();
    let [_, left] = resistor(&mut s, sheet, 0, 0);
    let [right, _] = resistor(&mut s, sheet, 20 * G, 0);
    wire(&mut s, sheet, WireEndpoint::Terminal(left), WireEndpoint::Terminal(right));
    let left_at = at(&s, sheet, left);
    let right_at = at(&s, sheet, right);
    let sda = label(&mut s, sheet, "SDA", "local", left);
    let i2c = label(&mut s, sheet, "I2C_DATA", "local", right);

    let before = s.snapshot().unwrap();
    let report = check(s.project().unwrap(), s.revision());
    assert!(Arc::ptr_eq(&before, &s.snapshot().unwrap()));
    assert_eq!((report.total_findings, report.total_errors), (1, 0));
    let finding = &report.findings[0];
    assert_eq!(finding.rule, RULE_ID);
    assert_eq!(finding.severity, "warning");
    assert_eq!(finding.net_name, "I2C_DATA");
    assert_eq!(finding.resolution, RESOLUTION_RULE);
    assert_eq!(finding.names, ["I2C_DATA", "SDA"]);
    assert!(finding.power_names.is_empty());
    let anchors: Vec<_> = finding.anchors.iter().map(|anchor| (anchor.kind, anchor.name.as_str(), anchor.object.as_str(), anchor.at)).collect();
    assert_eq!(anchors, [(AnchorKind::LocalLabel, "I2C_DATA", i2c.as_str(), right_at), (AnchorKind::LocalLabel, "SDA", sda.as_str(), left_at)]);
}

/// When two sheets resolve to the same primary alias (`BUS`), `resolution` still names the primary
/// alias selection rule (`bytewise_smallest_name`) and `net_name` shows the qualified display name.
#[test]
fn same_primary_name_on_two_sheets_qualifies_display_name_after_resolution() {
    let mut s = session();
    let parent = s.project().unwrap().sheet_target();
    apply(&mut s, CREATE_CHILD, json!({"sheet": parent.id(), "name": "Child", "x_nm": 0, "y_nm": 30 * G}));
    let child = s.project().unwrap().sheets().nth(1).unwrap().target;

    let [_, main_left] = resistor(&mut s, parent, 0, 0);
    let [main_right, _] = resistor(&mut s, parent, 20 * G, 0);
    wire(&mut s, parent, WireEndpoint::Terminal(main_left), WireEndpoint::Terminal(main_right));
    label(&mut s, parent, "BUS", "local", main_left);
    label(&mut s, parent, "Z_BUS", "local", main_right);

    let [_, child_left] = resistor(&mut s, child, 0, 0);
    let [child_right, _] = resistor(&mut s, child, 20 * G, 0);
    wire(&mut s, child, WireEndpoint::Terminal(child_left), WireEndpoint::Terminal(child_right));
    label(&mut s, child, "BUS", "local", child_left);
    label(&mut s, child, "Y_BUS", "local", child_right);

    let report = check(s.project().unwrap(), s.revision());
    assert_eq!((report.total_findings, report.total_errors), (2, 0));
    assert_eq!(report.findings[0].names, ["BUS", "Y_BUS"]);
    assert_eq!(report.findings[0].net_name, "Main/Child::BUS");
    assert_eq!(report.findings[0].resolution, RESOLUTION_RULE);
    assert_eq!(report.findings[1].names, ["BUS", "Z_BUS"]);
    assert_eq!(report.findings[1].net_name, "Main::BUS");
    assert_eq!(report.findings[1].resolution, RESOLUTION_RULE);
}

/// The report lists errors before warnings, so truncating its detail list keeps errors whose
/// names sort late.
#[test]
fn errors_come_first_in_the_report_order() {
    let finding = |severity: &'static str, name: &str| Finding {
        key: format!("{RULE_ID}/{name}"),
        rule: RULE_ID,
        severity,
        net_id: None,
        net_name: name.to_owned(),
        resolution: RESOLUTION_RULE,
        names: vec![name.to_owned()],
        power_names: Vec::new(),
        anchors: Vec::new(),
        total_anchors: 0,
        anchors_truncated: false,
        all_names: vec![name.to_owned()],
    };
    let mut findings = [finding("warning", "A"), finding("error", "Z"), finding("warning", "B")];
    findings.sort_by(report_order);
    let order: Vec<_> = findings.iter().map(|finding| finding.names[0].as_str()).collect();
    assert_eq!(order, ["Z", "A", "B"]);
}

/// The bundled example projects give their nets one name each.
#[test]
fn example_projects_have_no_findings() {
    for bytes in [
        &include_bytes!("../../../../../examples/dual-led.pc")[..],
        &include_bytes!("../../../../../examples/sensor-node.pc")[..],
        &include_bytes!("../../../../../examples/stm32-led-controller.pc")[..],
        &include_bytes!("../../../../../examples/track-group-spacing.pc")[..],
    ] {
        let project = crate::persistence::decode_packed(bytes).unwrap().project;
        let report = check(&project, 0);
        assert_eq!(report.total_findings, 0, "{:?}", report.findings);
    }
}

/// Load a synthetic `pcbcraft-footprint/14` definition with declared `net_ties` through `library.load_source`.
fn load_net_tie_footprint(s: &mut Session, library: &str, id: &str, pads: &[&str], groups: &[(&str, &[&str])]) {
    let pad_rows: Vec<_> = pads
        .iter()
        .enumerate()
        .map(|(i, number)| {
            json!({
                "number": number,
                "center": { "x_nm": i64::try_from(i).unwrap() * 2_000_000, "y_nm": 0 },
                "width_nm": 1_000_000,
                "height_nm": 1_000_000,
                "rotation": 0,
                "shape": "rectangle",
                "copper": "component_side"
            })
        })
        .collect();
    let tie_rows: Vec<_> = groups.iter().map(|(gid, members)| json!({ "id": gid, "pads": members })).collect();
    let footprint = json!({
        "format": crate::board::definition::USER_ARTWORK_FORMAT,
        "library": library,
        "id": id,
        "revision": 1,
        "name": id,
        "license": "MIT OR Apache-2.0",
        "source": { "kind": "original", "reference": "test", "locator": "test" },
        "pads": pad_rows,
        "graphics": [],
        "net_ties": tie_rows
    });
    let manifest = json!({
        "format": crate::library::LIBRARY_FORMAT,
        "id": library,
        "name": "Net tie test library",
        "license": "MIT OR Apache-2.0"
    });
    s.execute(
        "library.load_source",
        &json!({
            "source": library,
            "documents": {
                "library.json": manifest.to_string(),
                format!("footprints/{id}.json"): footprint.to_string()
            }
        }),
    )
    .unwrap();
}

/// Place a label at an arbitrary sheet point and return its endpoint JSON and object ID.
fn label_at(s: &mut Session, sheet: SheetTarget, name: &str, style: &str, at: Point) -> (Value, String) {
    apply(s, net_labels::ADD, json!({"sheet": sheet.id(), "name": name, "style": style, "x_nm": at.x_nm, "y_nm": at.y_nm}));
    let view = s.project().unwrap().for_sheet(sheet).unwrap();
    let label = view.net_labels().last().unwrap();
    (label.inspect()["endpoint"].clone(), label.object_id())
}

/// Draw a wire between two inspected endpoint JSON values.
fn wire_json(s: &mut Session, sheet: SheetTarget, from: &Value, to: &Value) {
    apply(s, DRAW_WIRE, json!({"sheet": sheet.id(), "from": from, "to": to, "bends": [], "auto_heal": false}));
}

/// Done test + bypass-short safety: joining AGND and GND through a 2-pin component assigned a
/// footprint with a declared net_ties group emits 0 findings and 1 accepted net tie; joining
/// AGND and GND by a plain wire or adding a bypass wire in parallel still emits 1 warning.
#[test]
fn declared_net_tie_accepts_agnd_and_gnd_while_plain_wire_and_bypass_short_warn() {
    let mut s = session();
    let sheet = s.project().unwrap().sheet_target();
    load_net_tie_footprint(&mut s, "tie-lib", "net-tie-2", &["1", "2"], &[("bridge", &["1", "2"])]);
    apply(&mut s, crate::PLACE_RESISTOR, json!({"sheet": sheet.id(), "x_nm": 0, "y_nm": 0}));
    apply(&mut s, crate::PLACE_RESISTOR, json!({"sheet": sheet.id(), "x_nm": 0, "y_nm": 10 * G}));
    let (component, symbol_id, symbol_at, pins_a, pins_b) = {
        let p = s.project().unwrap();
        let view = p.for_sheet(sheet).unwrap();
        let sym_a = &view.symbols()[0];
        let sym_b = &view.symbols()[1];
        (sym_a.component_id(), sym_a.id(), sym_a.position, sym_a.pins().to_vec(), sym_b.pins().to_vec())
    };
    let (agnd_end, _) = label_at(&mut s, sheet, "AGND", "local", pins_a[0]);
    let (gnd_end, _) = label_at(&mut s, sheet, "GND", "local", pins_a[1]);
    label_at(&mut s, sheet, "AGND", "local", pins_b[0]);
    label_at(&mut s, sheet, "GND", "local", pins_b[1]);
    apply(
        &mut s,
        crate::ASSIGN_FOOTPRINT,
        json!({
            "component": component,
            "library": "tie-lib",
            "definition": "net-tie-2",
            "definition_revision": 1,
            "mapping": { "1": "1", "2": "2" }
        }),
    );

    let before_rev = s.revision();
    let before_snap = s.snapshot().unwrap();
    let before_inspect = s.inspect();
    let report = s.project().unwrap().check_multiple_net_names(s.revision());
    assert_eq!(report.total_findings, 0);
    assert_eq!(report.total_errors, 0);
    assert!(report.findings.is_empty());
    assert_eq!(report.total_net_ties, 1);
    assert!(!report.truncated);
    assert!(!report.net_ties_truncated());
    assert_eq!(report.net_ties.len(), 1);
    let tie = &report.net_ties[0];
    assert_eq!(tie.part, component);
    assert_eq!(tie.reference, "R1");
    assert_eq!(tie.group, "bridge");
    assert_eq!(tie.total_nets, 2);
    assert_eq!(
        tie.nets,
        vec![TiedNet { net: "AGND".into(), resolved_name: "AGND".into() }, TiedNet { net: "GND".into(), resolved_name: "GND".into() }]
    );
    assert_eq!(tie.appearances.len(), 1);
    assert_eq!(tie.appearances[0].sheet, sheet);
    assert_eq!(tie.appearances[0].symbol, symbol_id);
    assert_eq!(tie.appearances[0].at, symbol_at);

    let ran_val = s.execute(erc::RUN, &json!({})).unwrap();
    assert_eq!(ran_val["erc_report"]["total_findings"], 0);
    let rule = ran_val["erc_report"]["rules"].as_array().unwrap().iter().find(|entry| entry["rule"] == RULE_ID).unwrap();
    assert_eq!(rule["total_findings"], 0);
    assert_eq!(rule["result"]["multiple_net_names_check"]["total_net_ties"], 1);
    assert_eq!(s.revision(), before_rev);
    assert!(Arc::ptr_eq(&before_snap, &s.snapshot().unwrap()));
    assert_eq!(s.inspect(), before_inspect);
    assert_eq!(serde_json::to_vec(&ran(&s)).unwrap(), serde_json::to_vec(&ran(&s)).unwrap());

    // Bypass-short safety: adding a plain wire connecting AGND and GND in parallel with the
    // net-tie component must still report one multiple_net_names warning (never suppressed),
    // and the tie group now touches only one shorted schematic net so net_ties omits it.
    wire_json(&mut s, sheet, &agnd_end, &gnd_end);
    let bypass = s.project().unwrap().check_multiple_net_names(s.revision());
    assert_eq!(bypass.total_findings, 1);
    assert_eq!(bypass.total_errors, 0);
    assert_eq!(bypass.findings[0].rule, RULE_ID);
    assert_eq!(bypass.findings[0].severity, "warning");
    assert_eq!(bypass.findings[0].names, ["AGND", "GND"]);
    assert_eq!(bypass.total_net_ties, 0);
    assert!(bypass.net_ties.is_empty());

    // Plain wire between AGND and GND (no net tie) produces one multiple_net_names warning.
    let mut plain = session();
    let plain_sheet = plain.project().unwrap().sheet_target();
    let (a, _) = label_at(&mut plain, plain_sheet, "AGND", "local", Point { x_nm: 0, y_nm: 0 });
    let (b, _) = label_at(&mut plain, plain_sheet, "GND", "local", Point { x_nm: 10 * G, y_nm: 0 });
    wire_json(&mut plain, plain_sheet, &a, &b);
    let plain_report = plain.project().unwrap().check_multiple_net_names(plain.revision());
    assert_eq!(plain_report.total_findings, 1);
    assert_eq!(plain_report.total_net_ties, 0);
}

/// Net ties work with a placed board footprint, with legacy placements lacking an explicit
/// board.assignments entry, and when fewer than two authored label names exist (generated nets).
/// Unconnected pads and 1-pin unnamed dangling wire stubs do not qualify as distinct tied nets.
#[test]
fn declared_net_tie_board_placement_legacy_and_few_authored_labels() {
    let mut s = Session::default();
    s.apply("project.new", &json!({"create_board": true})).unwrap();
    let sheet = s.project().unwrap().sheet_target();
    load_net_tie_footprint(&mut s, "tie-lib", "net-tie-2", &["1", "2"], &[("bridge", &["1", "2"])]);
    apply(&mut s, crate::PLACE_RESISTOR, json!({"sheet": sheet.id(), "x_nm": 0, "y_nm": 0}));
    let (component, pins) = {
        let p = s.project().unwrap();
        let view = p.for_sheet(sheet).unwrap();
        let sym = &view.symbols()[0];
        (sym.component_id(), sym.pins().to_vec())
    };
    label_at(&mut s, sheet, "AGND", "local", pins[0]);
    label_at(&mut s, sheet, "GND", "local", pins[1]);
    apply(
        &mut s,
        crate::ASSIGN_FOOTPRINT,
        json!({
            "component": component,
            "library": "tie-lib",
            "definition": "net-tie-2",
            "definition_revision": 1,
            "mapping": { "1": "1", "2": "2" }
        }),
    );
    apply(&mut s, crate::PLACE_ASSIGNED_FOOTPRINT, json!({"component": component, "x_nm": 10_000_000, "y_nm": 10_000_000}));
    let placed = ran(&s);
    assert_eq!(placed.multiple_net_names().unwrap().total_findings, 0);
    assert_eq!(placed.multiple_net_names().unwrap().total_net_ties, 1);

    // Legacy placed footprint fallback (no explicit board.assignments entry).
    let mut legacy = s.project().unwrap().clone();
    Arc::make_mut(&mut legacy.board).assignments.clear();
    let mut legacy_session = Session::default();
    legacy_session.open_snapshot(Arc::new(legacy));
    let legacy_report = ran(&legacy_session);
    assert_eq!(legacy_report.multiple_net_names().unwrap().total_net_ties, 1);
    assert_eq!(legacy_report.multiple_net_names().unwrap().net_ties[0].group, "bridge");

    // Zero authored label names: two distinct generated nets joined by a net tie must still be
    // collected without being skipped by the conflict-candidates fast path.
    let mut unnamed = session();
    let usheet = unnamed.project().unwrap().sheet_target();
    load_net_tie_footprint(&mut unnamed, "tie-lib", "net-tie-2", &["1", "2"], &[("bridge", &["1", "2"])]);
    apply(&mut unnamed, crate::PLACE_RESISTOR, json!({"sheet": usheet.id(), "x_nm": 0, "y_nm": 0}));
    apply(&mut unnamed, crate::PLACE_RESISTOR, json!({"sheet": usheet.id(), "x_nm": -20 * G, "y_nm": 0}));
    apply(&mut unnamed, crate::PLACE_RESISTOR, json!({"sheet": usheet.id(), "x_nm": 20 * G, "y_nm": 0}));
    let (tie_comp, t1, t2, p2, left_pin, right_pin) = {
        let p = unnamed.project().unwrap();
        let view = p.for_sheet(usheet).unwrap();
        let syms = view.symbols();
        (
            syms[0].component_id(),
            syms[0].terminals()[0].inspect(),
            syms[0].terminals()[1].inspect(),
            syms[0].pins()[1],
            syms[1].terminals()[1].inspect(),
            syms[2].terminals()[0].inspect(),
        )
    };
    apply(
        &mut unnamed,
        crate::ASSIGN_FOOTPRINT,
        json!({
            "component": tie_comp,
            "library": "tie-lib",
            "definition": "net-tie-2",
            "definition_revision": 1,
            "mapping": { "1": "1", "2": "2" }
        }),
    );
    // Unconnected pads: 0 ties.
    assert_eq!(check(unnamed.project().unwrap(), unnamed.revision()).total_net_ties, 0);
    // Connect pad 1 to left resistor (1 generated net), leave pad 2 with only a dangling stub wire: still 0 ties.
    wire_json(&mut unnamed, usheet, &left_pin, &t1);
    wire_json(&mut unnamed, usheet, &t2, &json!({"x_nm": p2.x_nm, "y_nm": p2.y_nm + 4 * G}));
    assert_eq!(check(unnamed.project().unwrap(), unnamed.revision()).total_net_ties, 0);
    // Connect pad 2 to right resistor (second distinct generated net): now 1 accepted net tie with 0 authored labels!
    wire_json(&mut unnamed, usheet, &t2, &right_pin);
    let unnamed_report = check(unnamed.project().unwrap(), unnamed.revision());
    assert_eq!(unnamed_report.total_findings, 0);
    assert_eq!(unnamed_report.total_net_ties, 1);
    assert_eq!(unnamed_report.net_ties[0].total_nets, 2);
    assert!(unnamed_report.net_ties[0].nets.iter().all(|n| !n.net.is_empty() && n.resolved_name.is_empty()));
}

/// Unrelated label checks (case_only_names, local_global_same_name, lone_global_label) stay
/// completely unaffected when a project declares accepted net ties.
#[test]
fn declared_net_tie_leaves_unrelated_label_checks_unaffected() {
    let mut s = session();
    let sheet = s.project().unwrap().sheet_target();
    load_net_tie_footprint(&mut s, "tie-lib", "net-tie-2", &["1", "2"], &[("bridge", &["1", "2"])]);
    apply(&mut s, crate::PLACE_RESISTOR, json!({"sheet": sheet.id(), "x_nm": 0, "y_nm": 0}));
    let (component, pins) = {
        let p = s.project().unwrap();
        let view = p.for_sheet(sheet).unwrap();
        let sym = &view.symbols()[0];
        (sym.component_id(), sym.pins().to_vec())
    };
    label_at(&mut s, sheet, "AGND", "local", pins[0]);
    label_at(&mut s, sheet, "GND", "local", pins[1]);
    apply(
        &mut s,
        crate::ASSIGN_FOOTPRINT,
        json!({
            "component": component,
            "library": "tie-lib",
            "definition": "net-tie-2",
            "definition_revision": 1,
            "mapping": { "1": "1", "2": "2" }
        }),
    );
    label_at(&mut s, sheet, "CLK", "local", Point { x_nm: 0, y_nm: 10 * G });
    label_at(&mut s, sheet, "clk", "local", Point { x_nm: 10 * G, y_nm: 10 * G });
    label_at(&mut s, sheet, "SHARED", "local", Point { x_nm: 0, y_nm: 20 * G });
    label_at(&mut s, sheet, "SHARED", "global", Point { x_nm: 10 * G, y_nm: 20 * G });
    label_at(&mut s, sheet, "SHARED", "global", Point { x_nm: 20 * G, y_nm: 20 * G });
    label_at(&mut s, sheet, "LONE_SIG", "global", Point { x_nm: 0, y_nm: 30 * G });

    let severities = erc::Severities { lone_global_label: erc::Severity::Error };
    let report = erc::run_with(s.project().unwrap(), s.revision(), false, severities);
    let nn = report.multiple_net_names().unwrap();
    assert_eq!(nn.total_findings, 0);
    assert_eq!(nn.total_net_ties, 1);
    let ln = report.label_names().unwrap();
    assert_eq!(ln.total_findings, 3);
    assert_eq!(ln.total_errors, 1);
    let rules: Vec<_> = ln.findings.iter().map(|f| f.rule).collect();
    assert_eq!(rules, [erc::label_names::CASE_ONLY, erc::label_names::LOCAL_GLOBAL, erc::label_names::LONE_GLOBAL]);
}

/// Truncation caps (256 ties, 64 nets per tie, 16 symbol appearances per tie) and reply-budget
/// trimming of `net_ties` before `findings`.
#[test]
fn declared_net_tie_truncation_caps_and_reply_budget() {
    // 1) > 256 ties cap (270 components across 3 sheets -> 256 listed, total_net_ties == 270, truncated == true).
    let mut many = session();
    apply(&mut many, crate::sheets::CREATE_SHEET, json!({"name": "Sheet2"}));
    apply(&mut many, crate::sheets::CREATE_SHEET, json!({"name": "Sheet3"}));
    let sheets: Vec<_> = many.project().unwrap().sheets().map(|s| s.target).collect();
    load_net_tie_footprint(&mut many, "tie-lib", "net-tie-2", &["1", "2"], &[("bridge", &["1", "2"])]);
    let mut parts = Vec::new();
    for (sheet_idx, &sheet) in sheets.iter().enumerate() {
        for i in 0..90i64 {
            let x = (i % 15) * 20 * G;
            let y = (i / 15) * 10 * G;
            apply(&mut many, crate::PLACE_RESISTOR, json!({"sheet": sheet.id(), "x_nm": x, "y_nm": y}));
            let (component, pins) = {
                let p = many.project().unwrap();
                let view = p.for_sheet(sheet).unwrap();
                let sym = view.symbols().last().unwrap();
                (sym.component_id(), sym.pins().to_vec())
            };
            parts.push(component.clone());
            label_at(&mut many, sheet, &format!("AGND_{sheet_idx}"), "local", pins[0]);
            label_at(&mut many, sheet, &format!("GND_{sheet_idx}"), "local", pins[1]);
            apply(
                &mut many,
                crate::ASSIGN_FOOTPRINT,
                json!({
                    "component": component,
                    "library": "tie-lib",
                    "definition": "net-tie-2",
                    "definition_revision": 1,
                    "mapping": { "1": "1", "2": "2" }
                }),
            );
        }
    }
    let report_many = ran(&many);
    let nn_many = report_many.multiple_net_names().unwrap();
    assert_eq!(nn_many.total_findings, 0);
    assert_eq!(nn_many.total_net_ties, 270);
    assert_eq!(nn_many.net_ties.len(), MAX_NET_TIES);
    assert!(nn_many.truncated);
    assert!(nn_many.net_ties_truncated());
    assert!(!nn_many.tie_appearances_truncated);
    assert_eq!(nn_many.net_ties[0].part, parts[0]);
    assert_eq!(nn_many.net_ties[255].part, parts[255]);

    // 2) > 64 distinct nets on one tie group (70-pin net tie -> 64 nets listed, total_nets == 70, truncated == true).
    let mut wide = session();
    let wsheet = wide.project().unwrap().sheet_target();
    let pin_nums: Vec<String> = (1..=70).map(|i| i.to_string()).collect();
    let pad_refs: Vec<&str> = pin_nums.iter().map(String::as_str).collect();
    let sym_terminals: Vec<_> = pin_nums.iter().map(|n| json!({"id": n, "electrical_type": "passive"})).collect();
    let sym_pins: Vec<_> = pin_nums
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let side = if i < 35 { -2 * G } else { 2 * G };
            let row = i64::try_from(i % 35).unwrap() - 17;
            json!({"terminal": n, "at_nm": [side, row * 2 * G]})
        })
        .collect();
    let sym_doc = json!({
        "format": "pcbcraft-symbol/8",
        "id": "wide-tie-sym",
        "revision": 1,
        "name": "Wide tie",
        "reference_prefix": "NT",
        "default_value": "NT",
        "terminals": sym_terminals,
        "units": [{"id": "main", "drawing": [{"type": "rect", "min_nm": [-G, -36 * G], "max_nm": [G, 36 * G]}], "pins": sym_pins}]
    });
    let pad_rows: Vec<_> = pad_refs
        .iter()
        .enumerate()
        .map(|(i, n)| {
            json!({
                "number": n,
                "center": { "x_nm": i64::try_from(i % 10).unwrap() * 2_000_000, "y_nm": i64::try_from(i / 10).unwrap() * 2_000_000 },
                "width_nm": 1_000_000,
                "height_nm": 1_000_000,
                "rotation": 0,
                "shape": "rectangle",
                "copper": "component_side"
            })
        })
        .collect();
    let fp_doc = json!({
        "format": crate::board::definition::USER_ARTWORK_FORMAT,
        "library": "wide-tie-lib",
        "id": "wide-tie-fp",
        "revision": 1,
        "name": "Wide tie fp",
        "license": "MIT OR Apache-2.0",
        "source": { "kind": "original", "reference": "test", "locator": "test" },
        "pads": pad_rows,
        "graphics": [],
        "net_ties": [{ "id": "star", "pads": pad_refs }]
    });
    let manifest = json!({"format": crate::library::LIBRARY_FORMAT, "id": "wide-tie-lib", "name": "Wide tie lib", "license": "MIT OR Apache-2.0"});
    wide.execute(
        "library.load_source",
        &json!({
            "source": "wide-tie-lib",
            "documents": {
                "library.json": manifest.to_string(),
                "symbols/wide-tie-sym.json": sym_doc.to_string(),
                "footprints/wide-tie-fp.json": fp_doc.to_string()
            }
        }),
    )
    .unwrap();
    let sym_def = wide.libraries().latest_symbol("wide-tie-lib", "wide-tie-sym").unwrap();
    let digest = library::sources::symbol_digest(&sym_def).unwrap();
    apply(
        &mut wide,
        PLACE_SYMBOL,
        json!({
            "sheet": wsheet.id(),
            "library": "wide-tie-lib",
            "definition": "wide-tie-sym",
            "definition_revision": sym_def.revision(),
            "definition_digest": digest,
            "x_nm": 0,
            "y_nm": 0
        }),
    );
    let (wcomp, wpins) = {
        let p = wide.project().unwrap();
        let view = p.for_sheet(wsheet).unwrap();
        let sym = &view.symbols()[0];
        (sym.component_id(), sym.pins().to_vec())
    };
    let mapping: serde_json::Map<String, Value> = pin_nums.iter().map(|n| (n.clone(), json!(n))).collect();
    apply(
        &mut wide,
        crate::ASSIGN_FOOTPRINT,
        json!({
            "component": wcomp,
            "library": "wide-tie-lib",
            "definition": "wide-tie-fp",
            "definition_revision": 1,
            "mapping": mapping
        }),
    );
    for (i, at) in wpins.into_iter().enumerate() {
        label_at(&mut wide, wsheet, &format!("NET_{i:02}"), "local", at);
    }
    let wnn = check(wide.project().unwrap(), wide.revision());
    assert_eq!(wnn.total_net_ties, 1);
    assert!(wnn.truncated);
    assert!(wnn.net_ties_truncated());
    assert!(!wnn.tie_appearances_truncated);
    assert_eq!(wnn.net_ties[0].total_nets, 70);
    assert_eq!(wnn.net_ties[0].nets.len(), MAX_TIE_NETS);
    assert_eq!(wnn.net_ties[0].nets[0].net, "NET_00");
    assert_eq!(wnn.net_ties[0].nets[63].net, "NET_63");

    // 3) > 16 symbol appearances on one multi-unit net-tie component -> 16 appearances, truncated == true.
    let mut multi = session();
    let msheet = multi.project().unwrap().sheet_target();
    let units: Vec<_> = (0..18)
        .map(|i| {
            let pin = if i == 0 {
                vec![json!({"terminal": "1", "at_nm": [-2 * G, 0]})]
            } else if i == 1 {
                vec![json!({"terminal": "2", "at_nm": [2 * G, 0]})]
            } else {
                vec![json!({"terminal": format!("{}", i + 1), "at_nm": [0, 2 * G]})]
            };
            json!({
                "id": format!("u{i:02}"),
                "drawing": [{"type": "rect", "min_nm": [-G, -G], "max_nm": [G, G]}],
                "pins": pin
            })
        })
        .collect();
    let mterminals: Vec<_> = (1..=18).map(|i| json!({"id": i.to_string(), "electrical_type": "passive"})).collect();
    let msym = json!({
        "format": "pcbcraft-symbol/8",
        "id": "multi-tie-sym",
        "revision": 1,
        "name": "Multi tie",
        "reference_prefix": "NT",
        "default_value": "NT",
        "terminals": mterminals,
        "units": units
    });
    let mpad_nums: Vec<String> = (1..=18).map(|i| i.to_string()).collect();
    let mpad_rows: Vec<_> = mpad_nums
        .iter()
        .enumerate()
        .map(|(i, n)| {
            json!({
                "number": n,
                "center": { "x_nm": i64::try_from(i).unwrap() * 2_000_000, "y_nm": 0 },
                "width_nm": 1_000_000,
                "height_nm": 1_000_000,
                "rotation": 0,
                "shape": "rectangle",
                "copper": "component_side"
            })
        })
        .collect();
    let mfp = json!({
        "format": crate::board::definition::USER_ARTWORK_FORMAT,
        "library": "multi-tie-lib",
        "id": "multi-tie-fp",
        "revision": 1,
        "name": "Multi tie fp",
        "license": "MIT OR Apache-2.0",
        "source": { "kind": "original", "reference": "test", "locator": "test" },
        "pads": mpad_rows,
        "graphics": [],
        "net_ties": [{ "id": "bridge", "pads": ["1", "2"] }]
    });
    let mmanifest = json!({"format": crate::library::LIBRARY_FORMAT, "id": "multi-tie-lib", "name": "Multi tie lib", "license": "MIT OR Apache-2.0"});
    multi
        .execute(
            "library.load_source",
            &json!({
                "source": "multi-tie-lib",
                "documents": {
                    "library.json": mmanifest.to_string(),
                    "symbols/multi-tie-sym.json": msym.to_string(),
                    "footprints/multi-tie-fp.json": mfp.to_string()
                }
            }),
        )
        .unwrap();
    let msym_def = multi.libraries().latest_symbol("multi-tie-lib", "multi-tie-sym").unwrap();
    let mdigest = library::sources::symbol_digest(&msym_def).unwrap();
    apply(
        &mut multi,
        PLACE_SYMBOL,
        json!({
            "sheet": msheet.id(),
            "library": "multi-tie-lib",
            "definition": "multi-tie-sym",
            "definition_revision": msym_def.revision(),
            "definition_digest": mdigest,
            "unit": "u00",
            "x_nm": 0,
            "y_nm": 0
        }),
    );
    let mcomp = multi.project().unwrap().for_sheet(msheet).unwrap().symbols()[0].component_id();
    for i in 1..18 {
        apply(
            &mut multi,
            crate::PLACE_UNIT,
            json!({
                "sheet": msheet.id(),
                "component": mcomp,
                "unit": format!("u{i:02}"),
                "x_nm": i64::from(i) * 10 * G,
                "y_nm": 0
            }),
        );
    }
    let (p1, p2) = {
        let p = multi.project().unwrap();
        let view = p.for_sheet(msheet).unwrap();
        let syms = view.symbols();
        (syms[0].pins()[0], syms[1].pins()[0])
    };
    label_at(&mut multi, msheet, "AGND", "local", p1);
    label_at(&mut multi, msheet, "GND", "local", p2);
    let mmapping: serde_json::Map<String, Value> = mpad_nums.iter().map(|n| (n.clone(), json!(n))).collect();
    apply(
        &mut multi,
        crate::ASSIGN_FOOTPRINT,
        json!({
            "component": mcomp,
            "library": "multi-tie-lib",
            "definition": "multi-tie-fp",
            "definition_revision": 1,
            "mapping": mmapping
        }),
    );
    let mnn = check(multi.project().unwrap(), multi.revision());
    assert_eq!(mnn.total_net_ties, 1);
    assert!(mnn.truncated);
    assert!(mnn.net_ties_truncated());
    assert!(mnn.tie_appearances_truncated);
    assert_eq!(mnn.net_ties[0].appearances.len(), MAX_TIE_APPEARANCES);

    // 4) Reply-budget trimming trims net_ties before findings, keeping totals exact.
    let mut budgeted = session();
    let bsheet = budgeted.project().unwrap().sheet_target();
    load_net_tie_footprint(&mut budgeted, "tie-lib", "net-tie-2", &["1", "2"], &[("bridge", &["1", "2"])]);
    apply(&mut budgeted, crate::PLACE_RESISTOR, json!({"sheet": bsheet.id(), "x_nm": 0, "y_nm": 0}));
    let (bcomp, bpins) = {
        let p = budgeted.project().unwrap();
        let view = p.for_sheet(bsheet).unwrap();
        let sym = &view.symbols()[0];
        (sym.component_id(), sym.pins().to_vec())
    };
    label_at(&mut budgeted, bsheet, "AGND", "local", bpins[0]);
    label_at(&mut budgeted, bsheet, "GND", "local", bpins[1]);
    apply(
        &mut budgeted,
        crate::ASSIGN_FOOTPRINT,
        json!({
            "component": bcomp,
            "library": "tie-lib",
            "definition": "net-tie-2",
            "definition_revision": 1,
            "mapping": { "1": "1", "2": "2" }
        }),
    );
    let (fa, _) = label_at(&mut budgeted, bsheet, "SDA", "local", Point { x_nm: 0, y_nm: 20 * G });
    let (fb, _) = label_at(&mut budgeted, bsheet, "I2C_DATA", "local", Point { x_nm: 10 * G, y_nm: 20 * G });
    wire_json(&mut budgeted, bsheet, &fa, &fb);
    let mut report = ran(&budgeted);
    let base_len = serde_json::to_vec(&json!({"result": super::super::budget::current(&report)})).unwrap().len();
    let rule_idx = report.rules.iter().position(|entry| entry.rule == RULE_ID).unwrap();
    if let erc::RuleResult::MultipleNetNamesCheck(nn) = &mut report.rules[rule_idx].result {
        nn.net_ties[0].group = "x".repeat(4096);
    }
    let limit = base_len + 512;
    super::super::budget::fit(&mut report, limit);
    let fitted = report.multiple_net_names().unwrap();
    assert!(fitted.truncated && report.rules[rule_idx].truncated);
    assert!(fitted.net_ties_truncated());
    assert!(!fitted.tie_appearances_truncated);
    assert!(fitted.net_ties.is_empty(), "net_ties must be trimmed before findings");
    assert_eq!(fitted.total_net_ties, 1);
    assert_eq!(fitted.findings.len(), 1, "findings must remain intact when trimming net_ties suffices");
    assert_eq!(fitted.total_findings, 1);
    assert!(serde_json::to_vec(&json!({"result": super::super::budget::current(&report)})).unwrap().len() <= limit);
}
