use super::*;
use crate::{
    DRAW_WIRE, PLACE_SYMBOL,
    erc::differential_pair::{MAX_FINDINGS, MemberPolarity, MemberState},
    nets::{Pair, PairState, Record, Retirement, State},
    no_connect::CHECK,
    persistence::encode_documents,
};
use uuid::Uuid;

/// A resistor with one pin wired to an open end: one unconnected pin and one dangling wire end.
fn stub() -> Session {
    let mut s = Session::default();
    s.apply("project.new", &json!({})).unwrap();
    s.apply(PLACE_SYMBOL, &json!({"definition":"resistor","x_nm":0,"y_nm":0,"expected_revision":s.revision()})).unwrap();
    let pin = s.project().unwrap().symbols()[0].terminals()[0];
    s.apply(DRAW_WIRE, &json!({"from":pin.inspect(),"to":{"x_nm":-25_400_000,"y_nm":0},"bends":[],"expected_revision":s.revision()})).unwrap();
    s
}

/// The registry lists rules in a fixed order with stable
/// ids and titles, and a run reports the rules in registry order with exact per-rule and overall
/// totals.
#[test]
fn registry_order_is_fixed_and_runs_follow_it() {
    let ids = rules().iter().map(|rule| rule.id).collect::<Vec<_>>();
    assert_eq!(
        ids,
        [
            "no_connect",
            "bus",
            "hierarchy_pairing",
            "undriven_input",
            "multiply_driven",
            "pin_conflict",
            "voltage_rating",
            "capacitor_polarity",
            "multiple_net_names",
            "missing_pull",
            "single_pin_net",
            "passive_only_net",
            "label_names",
            "differential_pair",
        ]
    );
    assert_eq!(rules()[0].title, "No-connect and unconnected pins");
    assert_eq!(rules()[1].title, "Bus names and entries");
    assert_eq!(rules()[2].title, "Unmatched hierarchical labels");
    assert_eq!(rules()[5].title, "Pin-type and interface conflicts");
    let s = stub();
    let report = run(s.project().unwrap(), s.revision());
    assert_eq!(report.rules.iter().map(|run| run.rule).collect::<Vec<_>>(), ids);
    assert_eq!(report.rules[0].title, rules()[0].title);
    assert_eq!(report.rules[0].total_findings, 2);
    assert!(!report.rules[0].truncated);
    assert_eq!(report.rules[1].title, rules()[1].title);
    assert_eq!(report.rules[1].total_findings, 0);
    assert!(!report.rules[1].truncated);
    assert_eq!(report.rules[2].title, rules()[2].title);
    assert_eq!(report.rules[2].total_findings, 0);
    assert!(!report.rules[2].truncated);
    assert_eq!(report.rules[3].title, "Undriven input nets");
    assert_eq!(report.rules[3].total_findings, 0);
    assert!(!report.rules[3].truncated);
    assert_eq!(report.rules[4].title, "Conflicting drivers");
    assert_eq!(report.rules[4].total_findings, 0);
    assert_eq!(report.rules[5].title, rules()[5].title);
    assert_eq!(report.rules[5].total_findings, 0);
    assert!(!report.rules[5].truncated);
    assert_eq!(report.rules[6].title, "Voltage ratings");
    assert_eq!(report.rules[6].total_findings, 0);
    assert!(!report.rules[6].truncated);
    assert_eq!(report.rules[7].title, "Capacitor polarity");
    assert_eq!(report.rules[7].total_findings, 0);
    assert!(!report.rules[7].truncated);
    assert_eq!(report.rules[8].title, "Nets with several names");
    assert_eq!(report.rules[8].total_findings, 0);
    assert!(!report.rules[8].truncated);
    assert_eq!(report.rules[9].title, "Missing pull resistors");
    assert_eq!(report.rules[9].total_findings, 0);
    assert!(!report.rules[9].truncated);
    let single = report.single_pin_net().unwrap();
    assert_eq!(single.total_findings, 1);
    let finding = &single.findings[0];
    assert!(finding.key.starts_with("single_pin_net/"));
    assert_eq!(finding.pins[0].target.part, s.project().unwrap().symbols()[0].component_id());
    assert_eq!(finding.pins[0].appearances[0].sheet, s.project().unwrap().sheet_target());
    assert!(!report.passive_only_net().unwrap().enabled);
    assert_eq!(report.rules[12].title, "Label name conflicts");
    assert_eq!(report.rules[12].total_findings, 0);
    assert!(!report.rules[12].truncated);
    assert_eq!(report.rules[13].title, "Differential pairs");
    assert_eq!(report.rules[13].total_findings, 0);
    assert!(!report.rules[13].truncated);
    assert_eq!((report.total_findings, report.total_errors()), (3, 0), "an open pin, a dangling end and a single-pin net");
    assert_eq!(report.project, s.project().unwrap().id());
    assert_eq!(report.revision, s.revision());
}

#[test]
fn connected_marker_does_not_hide_a_single_pin_net_after_reopening() {
    let mut s = stub();
    let part = s.project().unwrap().symbols()[0].component_id();
    s.apply(crate::no_connect::SET, &json!({"target":{"part":part,"terminal":"1"},"marked":true,"expected_revision":s.revision()})).unwrap();
    let reopened = crate::persistence::decode_documents(&encode_documents(s.snapshot().unwrap()).unwrap()).unwrap();
    let report = run_with_strict(&reopened, 42, true);
    assert!(report.no_connect().unwrap().findings.iter().any(|item| item.rule == "no_connect_connected"));
    assert_eq!(report.single_pin_net().unwrap().total_findings, 1);
    assert_eq!(report.passive_only_net().unwrap().total_findings, 0);
}

/// Two runs on one revision give byte-identical JSON, through the function and the command.
#[test]
fn runs_on_one_revision_are_byte_identical() {
    let mut s = stub();
    let first = serde_json::to_vec(&run(s.project().unwrap(), s.revision())).unwrap();
    let second = serde_json::to_vec(&run(s.project().unwrap(), s.revision())).unwrap();
    assert_eq!(first, second);
    let ran = serde_json::to_vec(&s.execute(RUN, &json!({})).unwrap()).unwrap();
    let again = serde_json::to_vec(&s.execute(RUN, &json!({})).unwrap()).unwrap();
    assert_eq!(ran, again);
    let reply: Value = serde_json::from_slice(&ran).unwrap();
    assert_eq!(serde_json::to_vec(&reply["erc_report"]).unwrap(), serde_json::to_vec(&serde_json::from_slice::<Value>(&first).unwrap()).unwrap());
}

/// Oversized details outside the conflict rule must also fit the complete frame.
#[test]
fn erc_budget_counts_escaped_strings_and_retains_totals_across_detail_lists() {
    let s = stub();
    let mut report = run(s.project().unwrap(), s.revision());
    if let RuleResult::NoConnectCheck(check) = &mut report.rules[0].result {
        check.findings[0].key = "\n".repeat(budget::MAX_FRAME_BYTES / 2);
    }
    budget::fit(&mut report, budget::MAX_FRAME_BYTES);
    let check = report.no_connect().unwrap();
    assert!(check.truncated && report.rules[0].truncated);
    assert!(check.findings.is_empty() && check.wire_findings.is_empty());
    assert_eq!((check.total_findings, report.rules[0].total_findings, report.total_findings), (2, 2, 3));
    let frame = json!({"result": budget::current(&report)});
    assert!(serde_json::to_vec(&frame).unwrap().len() <= budget::MAX_FRAME_BYTES);
}

/// Findings in the ERC report keep the keys the focused check has always produced:
/// `<rule>/<part>/<terminal>` for pins and `<rule>/<junction>` for wire ends.
#[test]
fn report_findings_keep_the_existing_keys() {
    let s = stub();
    let p = s.project().unwrap();
    let symbol = &p.symbols()[0];
    let unwired = symbol.terminals()[1];
    let junction = p.wire_end_targets().next().unwrap().0.junction;
    let report = run(p, s.revision());
    let check = report.no_connect().unwrap();
    let keys = check.findings.iter().map(|f| f.key.clone()).chain(check.wire_findings.iter().map(|f| f.key.clone())).collect::<Vec<_>>();
    assert_eq!(keys, [format!("unconnected_pin/{}/{}", symbol.component_id(), unwired.number()), format!("dangling_wire/{junction}")]);
    let direct = p.check_no_connects(s.revision());
    let direct_keys = direct.findings.iter().map(|f| f.key.clone()).chain(direct.wire_findings.iter().map(|f| f.key.clone())).collect::<Vec<_>>();
    assert_eq!(keys, direct_keys);
    assert_eq!(serde_json::to_value(check).unwrap(), serde_json::to_value(&direct).unwrap());
}

/// `schematic.check_no_connects` still answers with exactly the bytes it always has. The
/// expected text is written out here; only the fixture's generated identities are filled in.
#[test]
fn check_no_connects_response_is_byte_compatible() {
    let mut s = stub();
    let p = s.snapshot().unwrap();
    let symbol = &p.symbols()[0];
    let unwired = symbol.terminals()[1];
    let at = p.terminal_position(unwired).unwrap();
    let (end, end_at) = p.wire_end_targets().next().unwrap();
    let sheet = text(&p.sheets().next().unwrap().target);
    let project = text(&p.id());
    let (part, terminal, symbol_id, wire) = (symbol.component_id(), unwired.number().to_owned(), symbol.id(), p.wires()[0].id());
    let revision = s.revision();
    let expected = format!(
        concat!(
            r#"{{"no_connect_check":{{"findings":[{{"appearances":[{{"at":{{"x_nm":{x},"y_nm":{y}}},"sheet":{sheet},"symbol":"{symbol_id}"}}],"#,
            r#""key":"unconnected_pin/{part}/{terminal}","rule":"unconnected_pin","severity":"warning","target":{{"part":"{part}","terminal":"{terminal}"}}}}],"#,
            r#""markers":[],"project":{project},"revision":{revision},"total_findings":2,"total_markers":0,"truncated":false,"#,
            r#""wire_findings":[{{"appearance":{{"at":{{"x_nm":{ex},"y_nm":{ey}}},"sheet":{sheet},"wire":"{wire}"}},"#,
            r#""key":"dangling_wire/{junction}","rule":"dangling_wire","severity":"warning","target":{{"junction":"{junction}"}}}}],"#,
            r#""wire_markers":[]}},"revision":{revision}}}"#
        ),
        x = at.x_nm,
        y = at.y_nm,
        ex = end_at.x_nm,
        ey = end_at.y_nm,
        junction = end.junction,
        // concat! output cannot capture identifiers implicitly.
        sheet = sheet,
        symbol_id = symbol_id,
        part = part,
        terminal = terminal,
        project = project,
        revision = revision,
        wire = wire,
    );
    let response = s.execute(CHECK, &json!({})).unwrap();
    assert_eq!(serde_json::to_string(&response).unwrap(), expected);
    assert_eq!(s.apply(CHECK, &json!({})).unwrap(), revision);
    assert!(Arc::ptr_eq(&p, &s.snapshot().unwrap()));
}

/// Serialize a fixture identity independently of the report under test.
fn text<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap()
}

/// Running ERC changes no project data, history or revision. An edit makes the kept report
/// stale: the reply then carries no findings, only the revision it ran on and the rerun command.
/// A rerun is current again; Undo and Redo each make it stale, even when Redo restores the
/// same authored snapshot. Opening a project discards the report.
#[test]
fn a_run_is_read_only_and_goes_stale_after_an_edit() {
    let mut s = stub();
    assert_eq!(s.execute(REPORT, &json!({})).unwrap(), json!({"revision":s.revision(),"status":"not_run","rerun":RUN}));
    let before = s.snapshot().unwrap();
    let bytes = encode_documents(before.clone()).unwrap();
    let inspected = s.inspect();
    let revision = s.revision();
    let ran = s.execute(RUN, &json!({})).unwrap();
    assert_eq!(ran["status"], "current");
    assert_eq!(ran["erc_report"]["revision"], revision);
    assert_eq!(ran["erc_report"]["total_findings"], 3);
    assert_eq!(s.revision(), revision);
    assert!(Arc::ptr_eq(&before, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), bytes);
    assert_eq!(s.inspect(), inspected, "no undo step or other session-visible change");
    assert_eq!(s.execute(REPORT, &json!({})).unwrap(), ran);
    assert_eq!(s.erc_report().unwrap().1, Status::Current);

    s.apply("project.rename", &json!({"name":"Changed"})).unwrap();
    let stale = json!({
        "revision": s.revision(),
        "status": "stale",
        "report_revision": revision,
        "strict": false,
        "severities": {"lone_global_label": "ignore"},
        "rerun": RUN,
        "rerun_params": {"strict": false, "severities": {"lone_global_label": "ignore"}},
    });
    assert_eq!(s.execute(REPORT, &json!({})).unwrap(), stale);
    assert_eq!(s.erc_report().unwrap().1, Status::Stale);
    assert!(s.execute(REPORT, &json!({})).unwrap().get("erc_report").is_none());

    let after_edit = s.revision();
    let rerun = s.execute(RUN, &json!({})).unwrap();
    assert_eq!(rerun["status"], "current");
    assert_eq!(rerun["erc_report"]["revision"], after_edit);
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(s.execute(REPORT, &json!({})).unwrap()["status"], "stale", "Undo is a new revision");

    let after_undo = s.revision();
    let ran_after_undo = s.execute(RUN, &json!({})).unwrap();
    assert_eq!(ran_after_undo["status"], "current");
    assert_eq!(ran_after_undo["erc_report"]["revision"], after_undo);
    s.apply("edit.redo", &json!({})).unwrap();
    assert_ne!(s.revision(), after_edit, "Redo must not reuse the original edit revision");
    assert_eq!(
        s.execute(REPORT, &json!({})).unwrap(),
        json!({
            "revision": s.revision(),
            "status": "stale",
            "report_revision": after_undo,
            "strict": false,
            "severities": {"lone_global_label": "ignore"},
            "rerun": RUN,
            "rerun_params": {"strict": false, "severities": {"lone_global_label": "ignore"}},
        }),
        "Redo keeps the last run but no longer exposes its findings"
    );

    s.open_snapshot(before);
    assert!(s.erc_report().is_none());
    assert_eq!(s.execute(REPORT, &json!({})).unwrap()["status"], "not_run");
}

/// A strict run that becomes stale reports `strict: true` and `rerun_params: {"strict": true}`
/// so a caller following the stale handoff preserves passive-only checking on rerun.
#[test]
fn stale_strict_report_preserves_strict_mode_for_rerun() {
    let mut s = Session::default();
    s.apply("project.new", &json!({})).unwrap();
    s.apply(PLACE_SYMBOL, &json!({"definition":"resistor","x_nm":0,"y_nm":0,"expected_revision":s.revision()})).unwrap();
    s.apply(PLACE_SYMBOL, &json!({"definition":"resistor","x_nm":25_400_000,"y_nm":0,"expected_revision":s.revision()})).unwrap();
    let symbols: Vec<_> = s.project().unwrap().symbols().iter().map(|sym| sym.id()).collect();
    s.apply(
        crate::CONNECT_PINS,
        &json!({"from":{"symbol":symbols[0],"terminal":"1"},"to":{"symbol":symbols[1],"terminal":"1"},"expected_revision":s.revision()}),
    )
    .unwrap();

    let strict_rev = s.revision();
    let ran = s.execute(RUN, &json!({"strict": true})).unwrap();
    assert_eq!(ran["status"], "current");
    assert_eq!(ran["erc_report"]["strict"], true);
    assert_eq!(s.erc_report().unwrap().0.passive_only_net().unwrap().total_findings, 1);

    s.apply("project.rename", &json!({"name":"Edited"})).unwrap();
    let stale = s.execute(REPORT, &json!({})).unwrap();
    assert_eq!(
        stale,
        json!({
            "revision": s.revision(),
            "status": "stale",
            "report_revision": strict_rev,
            "strict": true,
            "severities": {"lone_global_label": "ignore"},
            "rerun": RUN,
            "rerun_params": {"strict": true, "severities": {"lone_global_label": "ignore"}},
        })
    );
    assert!(stale.get("erc_report").is_none());

    let rerun_cmd = stale["rerun"].as_str().unwrap();
    let rerun_params = &stale["rerun_params"];
    let refreshed = s.execute(rerun_cmd, rerun_params).unwrap();
    assert_eq!(refreshed["status"], "current");
    assert_eq!(refreshed["erc_report"]["revision"], s.revision());
    assert_eq!(refreshed["erc_report"]["strict"], true);
    let passive = s.erc_report().unwrap().0.passive_only_net().unwrap().clone();
    assert!(passive.enabled);
    assert_eq!(passive.total_findings, 1);
}

/// Closing a project discards its stored ERC report so a subsequent `project.new` starts in `not_run`.
#[test]
fn close_project_discards_erc_report_before_new_project() -> Result<(), CommandError> {
    let mut s = Session::default();
    s.execute("project.new", &json!({"name": "First"}))?;
    let ran = s.execute(RUN, &json!({}))?;
    assert_eq!(ran["status"], "current");
    assert_eq!(ran["erc_report"]["revision"], s.revision());

    s.close_project();
    s.execute("project.new", &json!({"name": "Second"}))?;

    assert_eq!(s.execute(REPORT, &json!({}))?, json!({"revision":s.revision(),"status":"not_run","rerun":RUN}));
    assert!(s.erc_report().is_none());
    Ok(())
}

/// Replacing the open project directly with `project.new` or `project.import_kicad_schematic`
/// (without `close_project`) discards the previous project's ERC report instead of leaking its
/// revision into the new project as stale.
#[test]
fn direct_project_new_and_kicad_import_discard_previous_erc_report() -> Result<(), CommandError> {
    const MINIMAL_KICAD_SCH: &str = r#"(kicad_sch (version 20231120) (uuid "aaaaaaaa-0000-4000-8000-000000000000") (lib_symbols))"#;
    let mut s = stub();
    let ran_first = s.execute(RUN, &json!({}))?;
    assert_eq!(ran_first["status"], "current");

    s.execute("project.new", &json!({"name": "Replacement"}))?;
    assert!(s.erc_report().is_none(), "project.new clears the previous project's ERC report");
    assert_eq!(s.execute(REPORT, &json!({}))?, json!({"revision":s.revision(),"status":"not_run","rerun":RUN}));

    let ran_second = s.execute(RUN, &json!({}))?;
    assert_eq!(ran_second["status"], "current");

    s.execute(crate::kicad_import::IMPORT, &json!({"name": "Imported", "text": MINIMAL_KICAD_SCH}))?;
    assert!(s.erc_report().is_none(), "KiCad import clears the previous project's ERC report");
    assert_eq!(s.execute(REPORT, &json!({}))?, json!({"revision":s.revision(),"status":"not_run","rerun":RUN}));
    Ok(())
}

/// Undoing across a project replacement never surfaces the newer project's ERC report on the
/// restored older project; redoing back to the project that ran ERC still reports that run stale.
#[test]
fn undo_across_project_replacement_hides_other_projects_erc_report() -> Result<(), CommandError> {
    let mut s = Session::default();
    s.execute("project.new", &json!({"name": "First"}))?;
    let first_id = s.project().unwrap().id();
    s.execute("project.new", &json!({"name": "Second"}))?;
    let second_id = s.project().unwrap().id();
    assert_ne!(first_id, second_id);

    let second_rev = s.revision();
    let ran = s.execute(RUN, &json!({}))?;
    assert_eq!(ran["status"], "current");

    s.apply("edit.undo", &json!({}))?;
    assert_eq!(s.project().unwrap().id(), first_id);
    assert!(s.erc_report().is_none(), "Undo into a different project must not leak the other project's report as stale");
    assert_eq!(s.execute(REPORT, &json!({}))?, json!({"revision":s.revision(),"status":"not_run","rerun":RUN}));

    s.apply("edit.redo", &json!({}))?;
    assert_eq!(s.project().unwrap().id(), second_id);
    assert_eq!(
        s.execute(REPORT, &json!({}))?,
        json!({
            "revision": s.revision(),
            "status": "stale",
            "report_revision": second_rev,
            "strict": false,
            "severities": {"lone_global_label": "ignore"},
            "rerun": RUN,
            "rerun_params": {"strict": false, "severities": {"lone_global_label": "ignore"}},
        })
    );
    Ok(())
}

/// Both commands need an open project and refuse unknown or invalid parameters. A
/// refused run leaves the kept report exactly as it was.
#[test]
fn erc_commands_need_a_project_and_validate_parameters() {
    let mut s = Session::default();
    for id in [RUN, REPORT] {
        let err = s.execute(id, &json!({})).unwrap_err();
        assert!(matches!(err, CommandError::Unavailable(ref m) if m.contains("no project is open")), "{id}: {err:?}");
    }
    let mut s = stub();
    for id in [RUN, REPORT] {
        let err = s.execute(id, &json!({"extra":true})).unwrap_err();
        assert!(matches!(err, CommandError::InvalidParams(ref m) if m.contains("has no parameter `extra`")), "{id}: {err:?}");
    }
    assert!(s.execute(RUN, &json!({"strict":1})).is_err());
    assert!(s.execute(REPORT, &json!({"strict":true})).is_err());
    assert!(s.erc_report().is_none(), "a refused run keeps no report");
    s.execute(RUN, &json!({})).unwrap();
    let (kept, _) = s.erc_report().unwrap();
    let err = s.execute(RUN, &json!({"extra":true})).unwrap_err();
    assert!(matches!(err, CommandError::InvalidParams(_)), "{err:?}");
    assert!(Arc::ptr_eq(&kept, &s.erc_report().unwrap().0), "a refused run never replaces the kept report");
}

/// A run covers every sheet of the project and still leaves the revision, the document bytes
/// and the undo history unchanged: the next Undo reverts the last real edit, not the run.
#[test]
fn a_run_over_three_sheets_changes_no_revision_bytes_or_history() {
    let mut s = Session::default();
    s.apply("project.new", &json!({})).unwrap();
    for name in ["Second", "Third"] {
        s.apply(crate::sheets::CREATE_SHEET, &json!({"name":name,"expected_revision":s.revision()})).unwrap();
    }
    let sheets = s.project().unwrap().sheets().map(|sheet| sheet.target).collect::<Vec<_>>();
    assert_eq!(sheets.len(), 3);
    for sheet in &sheets {
        s.apply(PLACE_SYMBOL, &json!({"sheet":sheet.id(),"definition":"header-4","x_nm":0,"y_nm":0,"expected_revision":s.revision()})).unwrap();
    }
    let before = s.snapshot().unwrap();
    let bytes = encode_documents(before.clone()).unwrap();
    let inspected = s.inspect();
    let revision = s.revision();
    let ran = s.execute(RUN, &json!({})).unwrap();
    assert_eq!(s.revision(), revision);
    assert!(Arc::ptr_eq(&before, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), bytes);
    assert_eq!(s.inspect(), inspected);
    let (report, _) = s.erc_report().unwrap();
    let check = report.no_connect().unwrap();
    assert_eq!(report.total_findings, 12, "four open header pins on each of three sheets");
    assert_eq!(ran["erc_report"]["total_findings"], 12);
    for sheet in &sheets {
        assert_eq!(check.findings.iter().filter(|finding| finding.appearances.iter().any(|at| at.sheet == *sheet)).count(), 4);
    }
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(s.project().unwrap().check_no_connects(s.revision()).total_findings, 8, "Undo reverted the last placement, not the run");
}

/// `schematic.run_erc` reaches `unmatched_hierarchical_label` through the shared ERC entry point
/// for a label on an unparented sheet and clears it once the sheet is placed on a parent.
#[test]
fn run_erc_reports_unmatched_hierarchical_label_and_clears_when_placed() {
    let mut s = Session::default();
    s.apply("project.new", &json!({})).unwrap();
    let main = s.project().unwrap().sheet_target();
    s.apply(crate::sheets::CREATE_SHEET, &json!({"name": "Sub", "expected_revision": s.revision()})).unwrap();
    let sub = s.project().unwrap().sheets().find(|sheet| sheet.name == "Sub").unwrap().target;
    s.apply(
        crate::hierarchy::ADD_LABEL,
        &json!({"sheet": sub.id(), "name": "CLK", "direction": "input", "x_nm": 5_080_000, "y_nm": 2_540_000, "expected_revision": s.revision()}),
    )
    .unwrap();

    let revision = s.revision();
    let ran = s.execute(RUN, &json!({})).unwrap();
    assert_eq!(s.revision(), revision);
    assert_eq!(s.execute(REPORT, &json!({})).unwrap(), ran);
    assert_eq!(ran["status"], "current");
    assert_eq!(ran["erc_report"]["total_findings"], 1);
    let rule = &ran["erc_report"]["rules"][2];
    assert_eq!(rule["rule"], "hierarchy_pairing");
    assert_eq!(rule["title"], "Unmatched hierarchical labels");
    assert_eq!(rule["total_findings"], 1);
    let finding = &rule["result"]["hierarchy_pairing"]["findings"][0];
    assert_eq!(finding["rule"], hierarchy_pairing::UNMATCHED_HIERARCHICAL_LABEL);
    assert_eq!(finding["severity"], "error");
    assert_eq!(finding["name"], "CLK");
    assert_eq!(finding["child"]["sheet"]["path"], "Sub");
    assert!(finding.get("parent").is_none());

    s.apply(
        crate::hierarchy::PLACE_SHEET,
        &json!({"sheet": main.id(), "child": sub.id(), "x_nm": 10_160_000, "y_nm": 0, "expected_revision": s.revision()}),
    )
    .unwrap();
    let after = s.execute(RUN, &json!({})).unwrap();
    assert_eq!(after["erc_report"]["total_findings"], 0);
    assert_eq!(after["erc_report"]["rules"][2]["total_findings"], 0);
}

/// Shared ERC stays deterministic and keeps exact totals under detail capping at the full
/// 64-sheet, 4,096-symbol schematic capacity with a single 4,096-pin global net.
#[test]
fn run_at_schematic_limits_preserves_exact_totals_and_determinism() {
    use crate::{CONNECT_PINS, clipboard, net_labels, selection::Selection, sheets::CREATE_SHEET};

    let mut s = Session::default();
    s.apply("project.new", &json!({"name":"ERC schematic limits"})).unwrap();
    let root = s.project().unwrap().sheet_target();
    for i in 0..64i64 {
        let params = json!({
            "sheet": root.id(),
            "definition": "resistor",
            "x_nm": (i % 32) * 12_700_000,
            "y_nm": (i / 32) * 12_700_000,
            "expected_revision": s.revision(),
        });
        s.apply(PLACE_SYMBOL, &params).unwrap();
    }
    let root_symbols: Vec<_> = s.project().unwrap().symbols().iter().map(|symbol| symbol.id()).collect();
    for pair in root_symbols.windows(2) {
        let params = json!({
            "sheet": root.id(),
            "from": {"symbol": pair[0], "terminal": "1"},
            "to": {"symbol": pair[1], "terminal": "1"},
            "expected_revision": s.revision(),
        });
        s.apply(CONNECT_PINS, &params).unwrap();
    }
    let copied = {
        let project = s.project().unwrap();
        let items = Selection {
            symbols: project.symbols().iter().map(|symbol| symbol.id()).collect(),
            wires: project.wires().iter().map(|wire| wire.id()).collect(),
            ..Selection::default()
        };
        s.execute(clipboard::COPY, &json!({"items": items, "expected_revision": s.revision()})).unwrap()["clipboard"].as_str().unwrap().to_owned()
    };
    for sheet_num in 2..=64 {
        s.apply(CREATE_SHEET, &json!({"name": format!("Sheet {sheet_num}"), "expected_revision": s.revision()})).unwrap();
    }
    let sheets: Vec<_> = s.project().unwrap().sheets().map(|sheet| sheet.target).collect();
    assert_eq!(sheets.len(), 64);
    for &sheet in &sheets[1..] {
        let params = json!({"text": copied, "sheet": sheet.sheet.to_string(), "x_nm": 0, "y_nm": 0, "expected_revision": s.revision()});
        s.apply(clipboard::PASTE, &params).unwrap();
    }
    for &sheet in &sheets {
        let pin1 = {
            let project = s.project().unwrap();
            let view = project.for_sheet(sheet).unwrap();
            view.terminal_position(view.symbols()[0].terminals()[0]).unwrap()
        };
        let params = json!({
            "sheet": sheet.id(),
            "name": "PERF_SHARED",
            "style": "global",
            "x_nm": pin1.x_nm,
            "y_nm": pin1.y_nm,
            "expected_revision": s.revision(),
        });
        s.apply(net_labels::ADD, &params).unwrap();
    }

    let project = s.snapshot().unwrap();
    let revision = s.revision();
    assert_eq!(project.sheets().len(), 64);
    assert_eq!(project.all_symbols().count(), 4096);
    assert_eq!(project.components().count(), 4096);
    assert_eq!(project.borrowed_electrical_connectivity().nets.iter().map(Vec::len).max(), Some(4096));

    let first = run(&project, revision);
    let second = run(&project, revision);
    assert_eq!(serde_json::to_vec(&first).unwrap(), serde_json::to_vec(&second).unwrap());
    assert_eq!(first.total_findings, 4096);
    let strict = run_with_strict(&project, revision, true);
    let passive = strict.passive_only_net().unwrap();
    assert_eq!(passive.total_findings, 1);
    assert_eq!(passive.findings[0].total_pins, 4096);
    assert_eq!(passive.findings[0].pins.len(), 64);
    assert!(passive.findings[0].pins_truncated);
    assert_eq!(first.total_errors(), 0);
    assert_eq!(first.rules.len(), rules().len());
    assert_eq!(first.rules[0].rule, "no_connect");
    assert_eq!(first.rules[0].total_findings, 4096);
    assert!(first.rules[0].truncated);
    let check = first.no_connect().unwrap();
    assert_eq!(check.findings.len(), 256);
    assert!(check.wire_findings.is_empty());
}

/// Resolve the active persistent net UUID for a named net via read-only registry inspection.
fn net_id_named(project: &Project, name: &str) -> Uuid {
    let inspected = project.inspect_net_registry().unwrap();
    let id = inspected["nets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|net| net["names"].as_array().unwrap().iter().any(|n| n.as_str() == Some(name)))
        .unwrap()["id"]
        .as_str()
        .unwrap();
    Uuid::parse_str(id).unwrap()
}

/// Build a synthetic project with two named nets through shared commands and declare one
/// differential pair linking their persistent net identities.
fn usb_pair_fixture() -> (Session, Pair, String, String) {
    let mut s = Session::default();
    s.apply("project.new", &json!({})).unwrap();
    for (index, name) in ["USB_P", "USB_N"].iter().enumerate() {
        s.apply(
            crate::net_labels::ADD,
            &json!({"name":name,"style":"local","x_nm":index as i64 * 25_400_000,"y_nm":0,"expected_revision":s.revision()}),
        )
        .unwrap();
    }
    let project = s.project().unwrap();
    let labels = project.net_labels();
    let pos_label = labels[0].object_id();
    let neg_label = labels[1].object_id();
    let positive = net_id_named(project, "USB_P");
    let negative = net_id_named(project, "USB_N");
    let pair = Pair { id: Uuid::from_u128(9000), positive, negative, name: "USB".into(), state: PairState::Active {} };
    let mut next = project.clone();
    Arc::make_mut(&mut next.net_registry).pairs = Arc::new(vec![Arc::new(pair.clone())]);
    s.change(next).unwrap();
    (s, pair, pos_label, neg_label)
}

/// Done test: a declared pair USB with only USB_P present reports one missing-negative-net error
/// naming the pair and the surviving positive net, without mutating project state or history.
#[test]
fn usb_pair_with_only_usb_p_declared_reports_one_error() {
    let (mut s, pair, _, neg_label) = usb_pair_fixture();
    s.apply(crate::net_labels::DELETE, &json!({"id":neg_label,"expected_revision":s.revision()})).unwrap();
    let before = s.snapshot().unwrap();
    let bytes = encode_documents(before.clone()).unwrap();
    let inspected = s.inspect();
    let revision = s.revision();

    let ran = s.execute(RUN, &json!({})).unwrap();
    assert_eq!(s.revision(), revision);
    assert!(Arc::ptr_eq(&before, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), bytes);
    assert_eq!(s.inspect(), inspected);

    let (report, status) = s.erc_report().unwrap();
    assert_eq!(status, Status::Current);
    assert_eq!(report.total_findings, 1);
    assert_eq!(report.total_errors(), 1);
    let dp = report.differential_pair().unwrap();
    assert_eq!(dp.project, before.id());
    assert_eq!(dp.revision, revision);
    assert_eq!(dp.total_pairs, 1);
    assert_eq!(dp.total_findings, 1);
    assert!(!dp.truncated);
    assert_eq!(dp.findings.len(), 1);
    let finding = &dp.findings[0];
    assert_eq!(finding.key, format!("missing_negative_net/{}", pair.id));
    assert_eq!(finding.rule, "missing_negative_net");
    assert_eq!(finding.severity, "error");
    assert_eq!(finding.target.pair, pair.id);
    assert_eq!(finding.target.pair_name, "USB");
    assert_eq!(finding.target.missing_polarity, MemberPolarity::Negative);
    assert_eq!(finding.target.missing_net, pair.negative);
    assert_eq!(finding.target.present_net, Some(pair.positive));
    assert_eq!(finding.target.present_net_name.as_deref(), Some("USB_P"));
    assert_eq!(finding.member_state, MemberState::RetiredRemoved);
    assert_eq!(finding.message, "Missing negative net for differential pair USB (positive net USB_P).");
    assert_eq!(ran["erc_report"]["total_findings"], 1);
    assert_eq!(ran["erc_report"]["rules"][13]["rule"], "differential_pair");
    assert_eq!(ran["erc_report"]["rules"][13]["total_findings"], 1);

    // Restoring USB_N through Undo clears the finding on the next run.
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(s.execute(REPORT, &json!({})).unwrap()["status"], "stale");
    s.execute(RUN, &json!({})).unwrap();
    let (restored, _) = s.erc_report().unwrap();
    assert_eq!(restored.total_findings, 0);
    assert_eq!(restored.differential_pair().unwrap().total_findings, 0);
}

/// The shared reply budget may drop pair details without losing the error or its count.
#[test]
fn frame_budget_trims_differential_pair_details_but_keeps_exact_errors() {
    let (mut s, _, _, neg_label) = usb_pair_fixture();
    s.apply(crate::net_labels::DELETE, &json!({"id":neg_label,"expected_revision":s.revision()})).unwrap();
    let mut report = run(s.project().unwrap(), s.revision());
    let limit = serde_json::to_vec(&json!({"result": budget::current(&report)})).unwrap().len() - 1;
    budget::fit(&mut report, limit);
    let pairs = report.differential_pair().unwrap();
    assert!(pairs.findings.is_empty() && pairs.truncated && report.rules[13].truncated);
    assert_eq!((pairs.total_findings, report.total_findings, report.total_errors()), (1, 1, 1));
    assert!(serde_json::to_vec(&json!({"result": budget::current(&report)})).unwrap().len() <= limit);
}

/// Deleting the positive member reports a missing-positive-net error; deleting both reports both.
#[test]
fn missing_positive_net_and_both_members_missing_report_exact_errors() {
    let (mut s, pair, pos_label, neg_label) = usb_pair_fixture();
    s.apply(crate::net_labels::DELETE, &json!({"id":pos_label,"expected_revision":s.revision()})).unwrap();
    let report = run(s.project().unwrap(), s.revision());
    let dp = report.differential_pair().unwrap();
    assert_eq!(dp.total_findings, 1);
    let finding = &dp.findings[0];
    assert_eq!(finding.key, format!("missing_positive_net/{}", pair.id));
    assert_eq!(finding.rule, "missing_positive_net");
    assert_eq!(finding.severity, "error");
    assert_eq!(finding.target.missing_polarity, MemberPolarity::Positive);
    assert_eq!(finding.target.missing_net, pair.positive);
    assert_eq!(finding.target.present_net, Some(pair.negative));
    assert_eq!(finding.target.present_net_name.as_deref(), Some("USB_N"));
    assert_eq!(finding.message, "Missing positive net for differential pair USB (negative net USB_N).");

    s.apply(crate::net_labels::DELETE, &json!({"id":neg_label,"expected_revision":s.revision()})).unwrap();
    let report = run(s.project().unwrap(), s.revision());
    let dp = report.differential_pair().unwrap();
    assert_eq!(dp.total_findings, 2);
    assert_eq!(dp.findings[0].rule, "missing_positive_net");
    assert_eq!(dp.findings[0].target.present_net, None);
    assert_eq!(dp.findings[0].target.present_net_name, None);
    assert_eq!(dp.findings[0].message, "Missing positive net for differential pair USB.");
    assert_eq!(dp.findings[1].rule, "missing_negative_net");
    assert_eq!(dp.findings[1].target.present_net, None);
    assert_eq!(dp.findings[1].target.present_net_name, None);
    assert_eq!(dp.findings[1].message, "Missing negative net for differential pair USB.");
}

/// Pairs come strictly from the explicit net-registry pair record, never from _P/_N suffixes.
#[test]
fn complete_pair_and_suffix_only_nets_report_no_errors() {
    let (mut s, _, pos_label, neg_label) = usb_pair_fixture();
    assert_eq!(run(s.project().unwrap(), s.revision()).differential_pair().unwrap().total_findings, 0);

    // Renaming both members away from _P/_N preserves the valid pair by persistent net identity.
    s.apply(crate::net_labels::SET, &json!({"id":pos_label,"name":"DATA_A","style":"local","x_nm":0,"y_nm":0,"expected_revision":s.revision()}))
        .unwrap();
    s.apply(
        crate::net_labels::SET,
        &json!({"id":neg_label,"name":"DATA_B","style":"local","x_nm":25_400_000,"y_nm":0,"expected_revision":s.revision()}),
    )
    .unwrap();
    assert_eq!(run(s.project().unwrap(), s.revision()).differential_pair().unwrap().total_findings, 0);

    // An unpaired _P-suffixed net does not synthesize a pair or produce an error.
    s.apply(crate::net_labels::ADD, &json!({"name":"SPI_P","style":"local","x_nm":50_800_000,"y_nm":0,"expected_revision":s.revision()})).unwrap();
    let dp = run(s.project().unwrap(), s.revision()).differential_pair().unwrap().clone();
    assert_eq!(dp.total_pairs, 1);
    assert_eq!(dp.total_findings, 0);
}

/// Merged and ambiguous pair members have no unique current network and report missing-member errors.
#[test]
fn ambiguous_and_merged_pair_members_report_missing_member_errors() {
    let (mut s, pair, _, _) = usb_pair_fixture();
    s.apply(crate::net_labels::ADD, &json!({"name":"BRANCH_A","style":"local","x_nm":50_800_000,"y_nm":0,"expected_revision":s.revision()})).unwrap();
    let branch_id = net_id_named(s.project().unwrap(), "BRANCH_A");
    let snapshot = crate::board::update::capture_source(s.project().unwrap()).unwrap();

    let mut merged = s.project().unwrap().clone();
    let neg_rec = Arc::make_mut(&mut Arc::make_mut(&mut merged.net_registry).records).iter_mut().find(|r| r.id == pair.negative).unwrap();
    neg_rec.state = State::Retired { snapshot: snapshot.clone(), reason: Retirement::Merged, successors: vec![branch_id] };
    let dp = run(&merged, s.revision()).differential_pair().unwrap().clone();
    assert_eq!(dp.total_findings, 1);
    assert_eq!(dp.findings[0].member_state, MemberState::RetiredMerged);

    let mut ambiguous = s.project().unwrap().clone();
    let neg_rec = Arc::make_mut(&mut Arc::make_mut(&mut ambiguous.net_registry).records).iter_mut().find(|r| r.id == pair.negative).unwrap();
    neg_rec.state = State::Ambiguous { snapshot, branches: vec![branch_id] };
    let dp = run(&ambiguous, s.revision()).differential_pair().unwrap().clone();
    assert_eq!(dp.total_findings, 1);
    assert_eq!(dp.findings[0].member_state, MemberState::Ambiguous);
}

/// Findings follow canonical pair-UUID order, serialize identically across runs, and bound detail
/// records at MAX_FINDINGS while reporting exact total_findings and truncated.
#[test]
fn differential_pair_erc_is_deterministic_and_bounded_at_max_findings() {
    let (s, pair, _, _) = usb_pair_fixture();
    let mut project = s.project().unwrap().clone();
    let snapshot = crate::board::update::capture_source(&project).unwrap();
    let template = project.net_registry.record(pair.positive).unwrap().clone();
    let pair_count = MAX_FINDINGS / 2 + 2;
    let expected_findings = pair_count * 2;
    let registry = Arc::make_mut(&mut project.net_registry);
    let records = Arc::make_mut(&mut registry.records);
    records.clear();
    let mut pairs = Vec::with_capacity(pair_count);
    for index in 0..pair_count {
        let positive = Uuid::from_u128(50_000 + (index * 2) as u128);
        let negative = Uuid::from_u128(50_001 + (index * 2) as u128);
        for (offset, id) in [(0u32, positive), (1u32, negative)] {
            records.push(Record {
                id,
                generated_number: Some(100 + (index * 2) as u32 + offset),
                state: State::Retired { snapshot: snapshot.clone(), reason: Retirement::Removed, successors: Vec::new() },
                ..template.clone()
            });
        }
        pairs.push(Arc::new(Pair {
            id: Uuid::from_u128(90_000 + index as u128),
            positive,
            negative,
            name: format!("PAIR_{index:03}"),
            state: PairState::Active {},
        }));
    }
    records.sort_by_key(|r| r.id);
    registry.pairs = Arc::new(pairs);
    project.net_registry.validate_pairs().unwrap();

    let first = run(&project, s.revision());
    let second = run(&project, s.revision());
    assert_eq!(serde_json::to_vec(&first).unwrap(), serde_json::to_vec(&second).unwrap());
    let dp = first.differential_pair().unwrap();
    assert_eq!(dp.total_pairs, pair_count);
    assert_eq!(dp.total_findings, expected_findings);
    assert_eq!(dp.findings.len(), MAX_FINDINGS);
    assert!(dp.truncated);
    assert!(dp.findings.windows(2).all(|w| w[0].target.pair <= w[1].target.pair));
}

/// Exact boundary around MAX_FINDINGS: 256 findings stays untruncated, 257 truncates to 256.
#[test]
fn differential_pair_erc_exact_cap_256_untruncated_and_257_truncated() {
    let (s, pair, _, _) = usb_pair_fixture();
    let mut project = s.project().unwrap().clone();
    let snapshot = crate::board::update::capture_source(&project).unwrap();
    let active_pos = project.net_registry.record(pair.positive).unwrap().clone();
    let retired_template = project.net_registry.record(pair.negative).unwrap().clone();

    let build_pairs = |project: &mut Project, both_missing_pairs: usize, extra_one_missing: bool| {
        let registry = Arc::make_mut(&mut project.net_registry);
        let records = Arc::make_mut(&mut registry.records);
        records.clear();
        let mut pairs = Vec::with_capacity(both_missing_pairs + usize::from(extra_one_missing));
        for index in 0..both_missing_pairs {
            let positive = Uuid::from_u128(60_000 + (index * 2) as u128);
            let negative = Uuid::from_u128(60_001 + (index * 2) as u128);
            for (offset, id) in [(0u32, positive), (1u32, negative)] {
                records.push(Record {
                    id,
                    generated_number: Some(200 + (index * 2) as u32 + offset),
                    state: State::Retired { snapshot: snapshot.clone(), reason: Retirement::Removed, successors: Vec::new() },
                    ..retired_template.clone()
                });
            }
            pairs.push(Arc::new(Pair {
                id: Uuid::from_u128(95_000 + index as u128),
                positive,
                negative,
                name: format!("CAP_{index:03}"),
                state: PairState::Active {},
            }));
        }
        if extra_one_missing {
            let missing_neg = Uuid::from_u128(70_001);
            records.push(active_pos.clone());
            records.push(Record {
                id: missing_neg,
                generated_number: Some(9_999),
                state: State::Retired { snapshot: snapshot.clone(), reason: Retirement::Removed, successors: Vec::new() },
                ..retired_template.clone()
            });
            pairs.push(Arc::new(Pair {
                id: Uuid::from_u128(99_999),
                positive: active_pos.id,
                negative: missing_neg,
                name: "CAP_EXTRA".into(),
                state: PairState::Active {},
            }));
        }
        records.sort_by_key(|r| r.id);
        registry.pairs = Arc::new(pairs);
        project.net_registry.validate_pairs().unwrap();
    };

    build_pairs(&mut project, MAX_FINDINGS / 2, false);
    let exact = run(&project, s.revision());
    let dp_exact = exact.differential_pair().unwrap();
    assert_eq!(dp_exact.total_pairs, MAX_FINDINGS / 2);
    assert_eq!(dp_exact.total_findings, MAX_FINDINGS);
    assert_eq!(dp_exact.findings.len(), MAX_FINDINGS);
    assert!(!dp_exact.truncated, "exact MAX_FINDINGS must not report truncated");

    build_pairs(&mut project, MAX_FINDINGS / 2, true);
    let over = run(&project, s.revision());
    let dp_over = over.differential_pair().unwrap();
    assert_eq!(dp_over.total_pairs, MAX_FINDINGS / 2 + 1);
    assert_eq!(dp_over.total_findings, MAX_FINDINGS + 1);
    assert_eq!(dp_over.findings.len(), MAX_FINDINGS);
    assert!(dp_over.truncated, "MAX_FINDINGS + 1 must report truncated");
}

/// Regression for scan-freedom and bounded stepping: differential-pair ERC never runs the O(N^2)
/// linear interface scan on 1,000+ distinct labels across sheets or linear registry scans on a
/// full 2,048-pair / 4,096-record registry, and bounded CheckJob stepping matches `erc::run`
/// byte-for-byte.
#[test]
fn differential_pair_erc_large_interfaces_and_full_registry_avoid_nested_scans() {
    // Part A: 1,000 distinct local labels (one interface row each) on four created sheets, plus
    // the declared USB pair with USB_P active and USB_N removed. The labels are placed directly
    // in the sheet geometry (MAX_LABELS = 256 per sheet) instead of 1,000 edit commands.
    let (mut s, _, _, neg_label) = usb_pair_fixture();
    s.apply(crate::net_labels::DELETE, &json!({"id":neg_label,"expected_revision":s.revision()})).unwrap();
    for index in 0..4 {
        s.apply(crate::sheets::CREATE_SHEET, &json!({"name":format!("Interfaces {index}"),"expected_revision":s.revision()})).unwrap();
    }
    let mut project = s.project().unwrap().clone();
    let template = project.net_labels()[0].clone();
    const LABELS: usize = 1_000;
    let per_sheet = LABELS / 4;
    let sheets = Arc::make_mut(&mut project.sheets);
    assert_eq!(sheets.len(), 5);
    for (sheet_index, sheet) in sheets.iter_mut().skip(1).enumerate() {
        sheet.net_labels = Arc::new(
            (0..per_sheet)
                .map(|offset| {
                    let index = sheet_index * per_sheet + offset;
                    crate::net_labels::Label {
                        id: 5_000_000 + index as u64,
                        name: format!("SIG_{index:04}"),
                        at: crate::Point { x_nm: (offset as i64 % 16) * 10_000_000, y_nm: (offset as i64 / 16) * 10_000_000 },
                        ..template.clone()
                    }
                })
                .collect(),
        );
        sheet.connectivity = Arc::default();
    }
    project.named_graph = Arc::default();
    let label_ids: Vec<u64> = (0..LABELS).map(|index| 5_000_000 + index as u64).collect();
    // Cold-cache RUN (connectivity and named graph rebuilt) on a separate session, timed.
    let mut cold = Session::default();
    cold.open_snapshot(Arc::new(project.clone()));
    crate::schematic::wiring::reset_linear_interface_visits();
    let started = std::time::Instant::now();
    cold.execute(RUN, &json!({})).unwrap();
    eprintln!("ERC_TIMING run_1000_labels_1_pair_cold_ms={:.3}", started.elapsed().as_secs_f64() * 1e3);
    assert_eq!(crate::schematic::wiring::linear_interface_visits(), 0, "cold RUN must not fall back to linear endpoint lookup");
    s.open_snapshot(Arc::new(project));

    // Scale proof: the pre-fix linear endpoint lookup costs >= 1 + ... + 1,000 row visits here.
    {
        let project = s.project().unwrap();
        let connectivity = project.borrowed_electrical_connectivity();
        crate::schematic::wiring::reset_linear_interface_visits();
        for id in &label_ids {
            assert!(connectivity.net_index_for_endpoint(crate::WireEndpoint::NetLabel(*id)).is_some());
        }
        let linear = crate::schematic::wiring::linear_interface_visits();
        assert!(linear >= LABELS * (LABELS + 1) / 2, "fixture must hold 1,000 distinct interface rows; linear lookup visited {linear}");
    }

    crate::schematic::wiring::reset_linear_interface_visits();
    crate::nets::reset_record_lookup_comparisons();
    let started = std::time::Instant::now();
    s.execute(RUN, &json!({})).unwrap();
    eprintln!("ERC_TIMING run_1000_labels_1_pair_ms={:.3}", started.elapsed().as_secs_f64() * 1e3);
    assert_eq!(
        crate::schematic::wiring::linear_interface_visits(),
        0,
        "differential-pair ERC must use indexed overview lookup rather than linear net_index_for_endpoint"
    );
    assert!(
        crate::nets::record_lookup_comparisons() <= 64,
        "expected O(log N) registry lookups for 1 pair, got {}",
        crate::nets::record_lookup_comparisons()
    );
    let (large_report, _) = s.erc_report().unwrap();
    let dp = large_report.differential_pair().unwrap();
    assert_eq!(dp.total_pairs, 1);
    assert_eq!(dp.total_findings, 1);
    assert_eq!(dp.findings[0].target.present_net_name.as_deref(), Some("USB_P"));

    // Part B: full native-limit 2,048 pairs / 4,096 records (mix of active and retired members).
    let (base, pair, _, _) = usb_pair_fixture();
    let mut full_project = base.project().unwrap().clone();
    let snapshot = crate::board::update::capture_source(&full_project).unwrap();
    let active_template = full_project.net_registry.record(pair.positive).unwrap().clone();
    let retired_template = full_project.net_registry.record(pair.negative).unwrap().clone();
    let registry = Arc::make_mut(&mut full_project.net_registry);
    let records = Arc::make_mut(&mut registry.records);
    records.clear();
    let mut pairs = Vec::with_capacity(crate::nets::MAX_PAIRS);
    for index in 0..crate::nets::MAX_PAIRS {
        let positive = Uuid::from_u128(100_000 + (index * 2) as u128);
        let negative = Uuid::from_u128(100_001 + (index * 2) as u128);
        let pos_state = if index == 0 {
            State::Active {}
        } else {
            State::Retired { snapshot: snapshot.clone(), reason: Retirement::Removed, successors: Vec::new() }
        };
        records.push(Record {
            id: positive,
            generated_number: Some(1 + (index * 2) as u32),
            state: pos_state,
            ..(if index == 0 { active_template.clone() } else { retired_template.clone() })
        });
        records.push(Record {
            id: negative,
            generated_number: Some(2 + (index * 2) as u32),
            state: State::Retired { snapshot: snapshot.clone(), reason: Retirement::Removed, successors: Vec::new() },
            ..retired_template.clone()
        });
        pairs.push(Arc::new(Pair {
            id: Uuid::from_u128(200_000 + index as u128),
            positive,
            negative,
            name: format!("FULL_{index:04}"),
            state: PairState::Active {},
        }));
    }
    records.sort_by_key(|r| r.id);
    registry.pairs = Arc::new(pairs);
    assert_eq!(full_project.net_registry.records.len(), crate::nets::MAX_RECORDS);
    assert_eq!(full_project.net_registry.pairs.len(), crate::nets::MAX_PAIRS);
    full_project.net_registry.validate_pairs().unwrap();

    crate::schematic::wiring::reset_linear_interface_visits();
    crate::nets::reset_record_lookup_comparisons();
    let started = std::time::Instant::now();
    let sync_report = run(&full_project, 7);
    eprintln!("ERC_TIMING run_2048_pairs_4096_records_ms={:.3}", started.elapsed().as_secs_f64() * 1e3);
    assert_eq!(crate::schematic::wiring::linear_interface_visits(), 0);
    // 4,096 lookups with binary search over 4,096 records take <= 13 comparisons each (<= 53,248),
    // versus ~8.39M comparisons for a linear scan.
    let comparisons = crate::nets::record_lookup_comparisons();
    assert!(comparisons > 0 && comparisons <= 64_000, "expected O(P log R) record lookups, got {comparisons}");
    let dp_full = sync_report.differential_pair().unwrap();
    assert_eq!(dp_full.total_pairs, crate::nets::MAX_PAIRS);
    assert_eq!(dp_full.total_findings, crate::nets::MAX_PAIRS * 2 - 1);
    assert_eq!(dp_full.findings.len(), MAX_FINDINGS);
    assert!(dp_full.truncated);
    assert_eq!(dp_full.findings[0].target.present_net_name.as_deref(), Some("USB_P"));

    // Verify bounded CheckJob stepping matches `erc::run` byte-for-byte with zero linear interface scans.
    let mut full_session = Session::default();
    full_session.open_snapshot(Arc::new(full_project));
    crate::schematic::wiring::reset_linear_interface_visits();
    let mut job = full_session.prepare_erc_job(&json!({})).unwrap();
    let mut steps = 0usize;
    let mut longest = std::time::Duration::ZERO;
    loop {
        let started = std::time::Instant::now();
        let finished = job.step(64);
        longest = longest.max(started.elapsed());
        if finished {
            break;
        }
        steps += 1;
        assert!(steps < 256);
    }
    eprintln!("ERC_TIMING job_2048_pairs_longest_step_ms={:.3} steps={steps}", longest.as_secs_f64() * 1e3);
    assert!(steps >= 32, "expected multiple bounded batches for 2,048 pairs, got {steps}");
    assert_eq!(crate::schematic::wiring::linear_interface_visits(), 0);
    let job_report = job.take_report().unwrap();
    let expected = run(full_session.project().unwrap(), full_session.revision());
    assert_eq!(serde_json::to_vec(&job_report).unwrap(), serde_json::to_vec(&expected).unwrap());
}

/// CheckJob matches `erc::run` byte-for-byte and atomic snapshot-qualified publication rejects
/// edited, undone, reopened (even on the same Arc snapshot), and foreign-session results.
#[test]
fn erc_check_job_matches_run_and_refuses_stale_reopened_publication() {
    let (mut s, _, _, neg_label) = usb_pair_fixture();
    s.apply(crate::net_labels::DELETE, &json!({"id":neg_label,"expected_revision":s.revision()})).unwrap();

    let mut job = s.prepare_erc_job(&json!({})).unwrap();
    let source = job.source().clone();
    assert!(source.is_current(&s));
    let mut steps = 0usize;
    while !job.step(1) {
        steps += 1;
        assert!(steps < 64);
    }
    let report = job.take_report().unwrap();
    let direct = run(s.project().unwrap(), s.revision());
    assert_eq!(serde_json::to_vec(&report).unwrap(), serde_json::to_vec(&direct).unwrap());

    // Current snapshot publishes cleanly.
    assert!(s.publish_erc_report(&source, report.clone()));
    assert_eq!(s.erc_report().unwrap().1, Status::Current);

    // Edit invalidates the captured source.
    s.apply("project.rename", &json!({"name":"Edited"})).unwrap();
    assert!(!source.is_current(&s));
    assert!(!s.publish_erc_report(&source, report.clone()));
    assert_eq!(s.erc_report().unwrap().1, Status::Stale);

    // Undo allocates a new revision, so the original source remains rejected.
    s.apply("edit.undo", &json!({})).unwrap();
    assert!(!source.is_current(&s));
    assert!(!s.publish_erc_report(&source, report.clone()));

    // Reopening the exact same Arc<Project> snapshot creates a new opening and rejects pre-reopen jobs.
    let same_snapshot = s.snapshot().unwrap();
    let mut pre_reopen = s.prepare_erc_job(&json!({})).unwrap();
    let pre_source = pre_reopen.source().clone();
    while !pre_reopen.step(64) {}
    let pre_report = pre_reopen.take_report().unwrap();
    s.open_snapshot(same_snapshot.clone());
    assert!(!pre_source.is_current(&s));
    assert!(!s.publish_erc_report(&pre_source, pre_report.clone()));
    assert!(s.erc_report().is_none(), "reopened session must not inherit or publish pre-reopen ERC");

    // A separate Session opened on the same snapshot also rejects another session's CheckSource.
    let mut other = Session::default();
    other.open_snapshot(same_snapshot);
    assert!(!pre_source.is_current(&other));
    assert!(!other.publish_erc_report(&pre_source, pre_report));
    assert!(other.erc_report().is_none());
}

/// Add a local net label named `name` and return its persistent net identity.
fn add_net(s: &mut Session, name: &str, x_nm: i64) -> Uuid {
    s.apply(crate::net_labels::ADD, &json!({"name":name,"style":"local","x_nm":x_nm,"y_nm":0,"expected_revision":s.revision()})).unwrap();
    net_id_named(s.project().unwrap(), name)
}

/// Done test: one net used by pairs A and B is one `net_in_multiple_pairs` error naming the net
/// and both pairs; the run is read-only and a project where each net has one pair is clean.
#[test]
fn one_net_in_pairs_a_and_b_reports_one_error() {
    let (mut s, usb, _, _) = usb_pair_fixture();
    let other = add_net(&mut s, "OTHER", 50_800_000);
    let a = Pair { id: Uuid::from_u128(9001), name: "A".into(), ..usb.clone() };
    let b = Pair { id: Uuid::from_u128(9002), positive: usb.positive, negative: other, name: "B".into(), state: PairState::Active {} };
    let mut project = s.project().unwrap().clone();
    Arc::make_mut(&mut project.net_registry).pairs = Arc::new(vec![Arc::new(a.clone()), Arc::new(b.clone())]);
    // Direct duplicate membership is rejected by the native registry. Check the rule on the
    // in-memory input; a valid-session path through a real topology edit is tested below.
    assert_eq!(project.net_registry.validate_pairs(), Err("A net may belong to at most one differential pair.".into()));
    let report = run(&project, s.revision());
    assert_eq!(report.total_findings, 1, "{report:?}");
    let dp = report.differential_pair().unwrap();
    assert_eq!((dp.total_findings, dp.truncated), (1, false));
    assert!(dp.findings.is_empty());
    let finding = &dp.shared_net_findings[0];
    assert_eq!(finding.rule, crate::erc::differential_pair::NET_IN_MULTIPLE_PAIRS);
    assert_eq!(finding.severity, "error");
    assert_eq!(finding.key, format!("net_in_multiple_pairs/{}", usb.positive));
    assert_eq!(finding.net, usb.positive);
    assert_eq!(finding.net_name, "USB_P");
    assert_eq!(
        finding.pairs.iter().map(|m| (m.pair, m.pair_name.as_str(), m.polarity, m.member)).collect::<Vec<_>>(),
        [(a.id, "A", MemberPolarity::Positive, usb.positive), (b.id, "B", MemberPolarity::Positive, usb.positive),]
    );
    assert_eq!(finding.message, "Net USB_P belongs to more than one differential pair: A (positive) and B (positive).");
    assert_eq!(serde_json::to_value(&report).unwrap(), serde_json::to_value(run(&project, s.revision())).unwrap());

    // Each net in one pair: clean.
    let spare = add_net(&mut s, "SPARE", 76_200_000);
    let mut project = s.project().unwrap().clone();
    let b = Pair { positive: spare, ..b };
    Arc::make_mut(&mut project.net_registry).pairs = Arc::new(vec![Arc::new(a), Arc::new(b)]);
    assert_eq!(run(&project, s.revision()).differential_pair().unwrap().total_findings, 0);
}

/// A schematic edit merges two distinct pair members into a fresh net. ERC names the new net
/// once, preserves the two original member identities, matches incremental `CheckJob`
/// byte-for-byte, and leaves project state and history alone.
#[test]
fn a_member_merged_into_another_pairs_net_reports_the_shared_net() {
    let (mut s, usb, _, _) = usb_pair_fixture();
    let b_p = add_net(&mut s, "B_P", 50_800_000);
    let b_n = add_net(&mut s, "B_N", 76_200_000);
    let b = Pair { id: Uuid::from_u128(9100), positive: b_p, negative: b_n, name: "B".into(), state: PairState::Active {} };
    let mut project = s.project().unwrap().clone();
    let b_label = project.net_labels().iter().find(|label| label.name == "B_P").unwrap().object_id();
    Arc::make_mut(&mut Arc::make_mut(&mut project.net_registry).pairs).push(Arc::new(b.clone()));
    s.change(project).unwrap();
    assert_eq!(s.execute(RUN, &json!({})).unwrap()["erc_report"]["total_findings"], 0);

    s.apply(
        crate::net_labels::SET,
        &json!({"id":b_label,"name":"USB_P","style":"local","x_nm":50_800_000,"y_nm":0,"expected_revision":s.revision()}),
    )
    .unwrap();
    let before = s.snapshot().unwrap();
    let bytes = encode_documents(before.clone()).unwrap();
    let revision = s.revision();
    let registry = &before.net_registry;
    let State::Retired { reason: Retirement::Merged, successors, .. } = &registry.record(b_p).unwrap().state else {
        panic!("expected the label edit to merge both positive members");
    };
    let [merged] = successors.as_slice() else { panic!("a merge has one successor") };
    assert!(![usb.positive, b_p].contains(merged));

    let ran = s.execute(RUN, &json!({})).unwrap();
    assert_eq!(s.execute(REPORT, &json!({})).unwrap(), ran);
    assert_eq!(s.revision(), revision);
    assert!(Arc::ptr_eq(&before, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), bytes);
    let (report, _) = s.erc_report().unwrap();
    let mut job = s.prepare_erc_job(&json!({})).unwrap();
    let mut steps = 0usize;
    while !job.step(1) {
        steps += 1;
        assert!(steps < 64);
    }
    let job_report = job.take_report().unwrap();
    assert_eq!(serde_json::to_vec(&job_report).unwrap(), serde_json::to_vec(&*report).unwrap());
    let dp = report.differential_pair().unwrap();
    assert_eq!(dp.total_findings, 3, "{dp:?}");
    assert_eq!(dp.findings.len(), 2);
    assert!(dp.findings.iter().all(|finding| finding.rule == "missing_positive_net"));
    assert_eq!(dp.shared_net_findings.len(), 1);
    let finding = &dp.shared_net_findings[0];
    assert_eq!((finding.net, finding.net_name.as_str()), (*merged, "USB_P"));
    assert_eq!(finding.pairs.iter().map(|m| (m.pair, m.member)).collect::<Vec<_>>(), [(usb.id, usb.positive), (b.id, b_p)]);
    let rules = ran["erc_report"]["rules"].as_array().unwrap();
    let dp_rule = rules.iter().find(|rule| rule["rule"] == "differential_pair").unwrap();
    assert_eq!(dp_rule["result"]["differential_pair_check"]["shared_net_findings"][0], json!(finding));

    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(s.execute(REPORT, &json!({})).unwrap()["status"], "stale");
    assert_eq!(s.execute(RUN, &json!({})).unwrap()["erc_report"]["total_findings"], 0);
}

/// Edge cases for `net_in_multiple_pairs`:
/// - merging positive and negative of ONE pair does not emit a shared-net error;
/// - a multi-hop merge chain across three pairs (with one pair contributing both members)
///   reports one finding in canonical `(pair, polarity)` order;
/// - deleting the merged net clears the shared-net finding;
/// - cycles terminate cleanly without findings, and `Retirement::Resolution` follows its unique successor.
#[test]
fn shared_net_edge_cases_single_pair_multihop_removed_resolution_and_cycle() {
    // 1. Merging both members of just ONE pair must not produce a shared-net error.
    {
        let (mut s, _, _, neg_label) = usb_pair_fixture();
        s.apply(
            crate::net_labels::SET,
            &json!({"id":neg_label,"name":"USB_P","style":"local","x_nm":25_400_000,"y_nm":0,"expected_revision":s.revision()}),
        )
        .unwrap();
        let report = run(s.project().unwrap(), s.revision());
        let dp = report.differential_pair().unwrap();
        assert!(dp.shared_net_findings.is_empty(), "{dp:?}");
        assert_eq!(dp.findings.len(), 2);
        assert_eq!(dp.total_findings, 2);
    }

    // 2. Multi-hop merge chain + 3 distinct pairs (USB contributes both + and -).
    let (mut s, usb, _, usb_neg_label) = usb_pair_fixture();
    let b_p = add_net(&mut s, "B_P", 50_800_000);
    let b_n = add_net(&mut s, "B_N", 76_200_000);
    let c_p = add_net(&mut s, "C_P", 101_600_000);
    let c_n = add_net(&mut s, "C_N", 127_000_000);
    let b = Pair { id: Uuid::from_u128(9100), positive: b_p, negative: b_n, name: "B".into(), state: PairState::Active {} };
    let c = Pair { id: Uuid::from_u128(9200), positive: c_p, negative: c_n, name: "C".into(), state: PairState::Active {} };
    let mut project = s.project().unwrap().clone();
    let label_id = |name: &str| project.net_labels().iter().find(|label| label.name == name).unwrap().object_id();
    let b_p_label = label_id("B_P");
    let c_n_label = label_id("C_N");
    Arc::make_mut(&mut Arc::make_mut(&mut project.net_registry).pairs).extend([Arc::new(b.clone()), Arc::new(c.clone())]);
    s.change(project).unwrap();

    // Hop 1: B_P -> USB_P (merges USB_P + B_P -> M1).
    s.apply(
        crate::net_labels::SET,
        &json!({"id":b_p_label,"name":"USB_P","style":"local","x_nm":50_800_000,"y_nm":0,"expected_revision":s.revision()}),
    )
    .unwrap();
    // Hop 2: USB_N -> USB_P (merges M1 + USB_N -> M2; USB now contributes both + and -).
    s.apply(
        crate::net_labels::SET,
        &json!({"id":usb_neg_label,"name":"USB_P","style":"local","x_nm":25_400_000,"y_nm":0,"expected_revision":s.revision()}),
    )
    .unwrap();
    // Hop 3: C_N -> USB_P (merges M2 + C_N -> M3).
    s.apply(
        crate::net_labels::SET,
        &json!({"id":c_n_label,"name":"USB_P","style":"local","x_nm":127_000_000,"y_nm":0,"expected_revision":s.revision()}),
    )
    .unwrap();

    let live_usb_p = net_id_named(s.project().unwrap(), "USB_P");
    let dp = run(s.project().unwrap(), s.revision()).differential_pair().unwrap().clone();
    assert_eq!(dp.shared_net_findings.len(), 1, "{dp:?}");
    let finding = &dp.shared_net_findings[0];
    assert_eq!((finding.net, finding.net_name.as_str()), (live_usb_p, "USB_P"));
    assert_eq!(
        finding.pairs.iter().map(|m| (m.pair, m.pair_name.as_str(), m.polarity, m.member)).collect::<Vec<_>>(),
        [
            (usb.id, "USB", MemberPolarity::Positive, usb.positive),
            (usb.id, "USB", MemberPolarity::Negative, usb.negative),
            (b.id, "B", MemberPolarity::Positive, b_p),
            (c.id, "C", MemberPolarity::Negative, c_n),
        ]
    );
    assert_eq!(
        finding.message,
        "Net USB_P belongs to more than one differential pair: USB (positive), USB (negative), B (positive) and C (negative)."
    );

    // 3. Removing every label of the merged net retires it: no shared-net error for a dead net.
    let usb_p_labels: Vec<_> =
        s.project().unwrap().net_labels().iter().filter(|label| label.name == "USB_P").map(|label| label.object_id()).collect();
    for id in usb_p_labels {
        s.apply(crate::net_labels::DELETE, &json!({"id":id,"expected_revision":s.revision()})).unwrap();
    }
    let after_delete = run(s.project().unwrap(), s.revision());
    assert!(after_delete.differential_pair().unwrap().shared_net_findings.is_empty());

    // 4. Synthetic merge cycle terminates cleanly; Retirement::Resolution follows its unique successor.
    let (mut s2, pair_a, _, _) = usb_pair_fixture();
    let extra = add_net(&mut s2, "EXTRA", 50_800_000);
    let spare2 = add_net(&mut s2, "SPARE2", 76_200_000);
    let mut cyclic = s2.project().unwrap().clone();
    let template = cyclic.net_registry.record(pair_a.positive).unwrap().clone();
    let snapshot = crate::board::update::capture_source(&cyclic).unwrap();
    let cyc_x = Uuid::from_u128(99_001);
    let cyc_y = Uuid::from_u128(99_002);
    let res_branch = Uuid::from_u128(99_003);
    let reg = Arc::make_mut(&mut cyclic.net_registry);
    let records = Arc::make_mut(&mut reg.records);
    records.push(Record {
        id: cyc_x,
        state: State::Retired { snapshot: snapshot.clone(), reason: Retirement::Merged, successors: vec![cyc_y] },
        ..template.clone()
    });
    records.push(Record {
        id: cyc_y,
        state: State::Retired { snapshot: snapshot.clone(), reason: Retirement::Merged, successors: vec![cyc_x] },
        ..template.clone()
    });
    records.push(Record {
        id: res_branch,
        state: State::Retired { snapshot, reason: Retirement::Resolution, successors: vec![pair_a.positive] },
        ..template
    });
    records.sort_by_key(|record| record.id);
    let pair_cyc1 = Pair { id: Uuid::from_u128(9301), positive: cyc_x, negative: extra, name: "CYC1".into(), state: PairState::Active {} };
    let pair_cyc2 = Pair { id: Uuid::from_u128(9302), positive: cyc_y, negative: spare2, name: "CYC2".into(), state: PairState::Active {} };
    let pair_res = Pair { id: Uuid::from_u128(9303), positive: res_branch, negative: extra, name: "RES".into(), state: PairState::Active {} };
    Arc::make_mut(&mut cyclic.net_registry).pairs = Arc::new(vec![Arc::new(pair_cyc1), Arc::new(pair_cyc2)]);
    let cyc_dp = run(&cyclic, s2.revision()).differential_pair().unwrap().clone();
    assert!(cyc_dp.shared_net_findings.is_empty(), "{cyc_dp:?}");

    // Resolution continuation: pair_res.positive (retired_resolution -> pair_a.positive) shares pair_a.positive with pair_a.
    Arc::make_mut(&mut cyclic.net_registry).pairs = Arc::new(vec![Arc::new(pair_a.clone()), Arc::new(pair_res)]);
    let res_dp = run(&cyclic, s2.revision()).differential_pair().unwrap().clone();
    assert_eq!(res_dp.shared_net_findings.len(), 1, "{res_dp:?}");
    assert_eq!(res_dp.shared_net_findings[0].net, pair_a.positive);
    assert_eq!(
        res_dp.shared_net_findings[0].pairs.iter().map(|m| (m.pair_name.as_str(), m.member)).collect::<Vec<_>>(),
        [("USB", pair_a.positive), ("RES", res_branch)]
    );
}

/// Shared-net findings share the `MAX_FINDINGS` cap with missing-member findings, sort
/// canonically by net UUID, match incremental `CheckJob` byte-for-byte, and serialize to
/// identical bytes across runs.
#[test]
fn shared_net_findings_share_max_findings_bound_and_deterministic_order() {
    let (mut s, usb, _, neg_label) = usb_pair_fixture();
    let sh0 = add_net(&mut s, "SH_0", 50_800_000);
    let sh1 = add_net(&mut s, "SH_1", 76_200_000);
    let sh2 = add_net(&mut s, "SH_2", 101_600_000);
    let sh3 = add_net(&mut s, "SH_3", 127_000_000);
    // Retire usb.negative so we have a valid retired template record.
    s.apply(crate::net_labels::DELETE, &json!({"id":neg_label,"expected_revision":s.revision()})).unwrap();

    let mut next = s.project().unwrap().clone();
    let registry = Arc::make_mut(&mut next.net_registry);
    let retired_template = registry.record(usb.negative).unwrap().clone();
    let records = Arc::make_mut(&mut registry.records);
    let pairs = Arc::make_mut(&mut registry.pairs);
    pairs.clear();

    // 127 pairs with 2 retired members each => 254 missing-member findings.
    let retired_pair_count = (MAX_FINDINGS - 2) / 2;
    for index in 0..retired_pair_count {
        let positive = Uuid::from_u128(60_000 + (index * 2) as u128);
        let negative = Uuid::from_u128(60_001 + (index * 2) as u128);
        for (offset, id) in [(0, positive), (1, negative)] {
            records.push(Record { id, generated_number: Some(200 + (index * 2) as u32 + offset), ..retired_template.clone() });
        }
        pairs.push(Arc::new(Pair {
            id: Uuid::from_u128(80_000 + index as u128),
            positive,
            negative,
            name: format!("RET_{index:03}"),
            state: PairState::Active {},
        }));
    }
    // 4 shared positive nets plus shared negative `usb.positive` across 8 active pairs => 5 shared-net
    // findings; total = 254 + 5 = 259, so only 2 shared-net findings fit in the shared MAX_FINDINGS = 256 cap.
    let shared_nets = [sh0, sh1, sh2, sh3];
    for (index, &net) in shared_nets.iter().enumerate() {
        for dup in 0..2 {
            pairs.push(Arc::new(Pair {
                id: Uuid::from_u128(90_000 + (index * 2 + dup) as u128),
                positive: net,
                negative: usb.positive,
                name: format!("SH_{index}_{dup}"),
                state: PairState::Active {},
            }));
        }
    }
    records.sort_by_key(|record| record.id);
    pairs.sort_by_key(|pair| pair.id);

    let first = run(&next, s.revision());
    let second = run(&next, s.revision());
    assert_eq!(serde_json::to_vec(&first).unwrap(), serde_json::to_vec(&second).unwrap());
    let dp = first.differential_pair().unwrap();
    assert_eq!(dp.findings.len(), MAX_FINDINGS - 2);
    assert_eq!(dp.shared_net_findings.len(), 2);
    assert_eq!(dp.findings.len() + dp.shared_net_findings.len(), MAX_FINDINGS);
    assert_eq!(dp.total_findings, (MAX_FINDINGS - 2) + 5);
    assert!(dp.truncated);
    let mut expected_nets = [usb.positive, sh0, sh1, sh2, sh3];
    expected_nets.sort();
    assert_eq!(dp.shared_net_findings.iter().map(|f| f.net).collect::<Vec<_>>(), expected_nets[..2]);

    let mut job_session = Session::default();
    job_session.open_snapshot(Arc::new(next));
    let mut job = job_session.prepare_erc_job(&json!({})).unwrap();
    let mut steps = 0usize;
    while !job.step(32) {
        steps += 1;
        assert!(steps < 64);
    }
    let job_report = job.take_report().unwrap();
    let expected_job = run(job_session.project().unwrap(), job_session.revision());
    assert_eq!(serde_json::to_vec(&job_report).unwrap(), serde_json::to_vec(&expected_job).unwrap());
}

/// Full native-limit scale proof for shared-net merge chains: 2,048 pairs / 4,096 records where a
/// 2,047-hop merge chain converges onto one active net walks each node once (memoized O(P log R),
/// never O(P^2)), avoids linear interface scans, and matches bounded `CheckJob` stepping.
#[test]
fn shared_net_full_registry_merge_chain_and_check_job_avoid_nested_scans() {
    let (base, pair, _, _) = usb_pair_fixture();
    let mut full = base.project().unwrap().clone();
    let snapshot = crate::board::update::capture_source(&full).unwrap();
    let active_template = full.net_registry.record(pair.positive).unwrap().clone();
    let retired_template = full.net_registry.record(pair.negative).unwrap().clone();
    let registry = Arc::make_mut(&mut full.net_registry);
    let records = Arc::make_mut(&mut registry.records);
    records.clear();
    let mut pairs = Vec::with_capacity(crate::nets::MAX_PAIRS);
    for index in 0..crate::nets::MAX_PAIRS {
        let positive = Uuid::from_u128(300_000 + (index * 2) as u128);
        let negative = Uuid::from_u128(300_001 + (index * 2) as u128);
        let pos_state = if index == 0 {
            State::Active {}
        } else {
            let prev = Uuid::from_u128(300_000 + ((index - 1) * 2) as u128);
            State::Retired { snapshot: snapshot.clone(), reason: Retirement::Merged, successors: vec![prev] }
        };
        records.push(Record {
            id: positive,
            generated_number: Some(1 + (index * 2) as u32),
            state: pos_state,
            ..(if index == 0 { active_template.clone() } else { retired_template.clone() })
        });
        records.push(Record {
            id: negative,
            generated_number: Some(2 + (index * 2) as u32),
            state: State::Retired { snapshot: snapshot.clone(), reason: Retirement::Removed, successors: Vec::new() },
            ..retired_template.clone()
        });
        pairs.push(Arc::new(Pair {
            id: Uuid::from_u128(400_000 + index as u128),
            positive,
            negative,
            name: format!("CHAIN_{index:04}"),
            state: PairState::Active {},
        }));
    }
    records.sort_by_key(|r| r.id);
    registry.pairs = Arc::new(pairs);
    full.net_registry.validate_pairs().unwrap();

    crate::schematic::wiring::reset_linear_interface_visits();
    crate::nets::reset_record_lookup_comparisons();
    let started = std::time::Instant::now();
    let sync_report = run(&full, 9);
    eprintln!("ERC_TIMING shared_chain_2048_pairs_4096_records_ms={:.3}", started.elapsed().as_secs_f64() * 1e3);
    assert_eq!(crate::schematic::wiring::linear_interface_visits(), 0);
    let comparisons = crate::nets::record_lookup_comparisons();
    // Memoized chain walk + binary search: <= ~6,145 lookups * 13 comparisons (~80k), vs >25M unmemoized.
    assert!(comparisons > 0 && comparisons <= 100_000, "expected memoized O(P log R) lookups, got {comparisons}");
    let dp = sync_report.differential_pair().unwrap();
    assert_eq!(dp.total_pairs, crate::nets::MAX_PAIRS);
    // 2,047 retired positives + 2,048 retired negatives + 1 shared-net finding = 4,096.
    assert_eq!(dp.total_findings, crate::nets::MAX_PAIRS * 2);
    assert_eq!(dp.findings.len(), MAX_FINDINGS);
    assert!(dp.truncated);

    // Bounded CheckJob stepping matches `erc::run` byte-for-byte with zero linear interface scans.
    let mut job_session = Session::default();
    job_session.open_snapshot(Arc::new(full));
    crate::schematic::wiring::reset_linear_interface_visits();
    let mut job = job_session.prepare_erc_job(&json!({})).unwrap();
    let mut steps = 0usize;
    let mut longest = std::time::Duration::ZERO;
    loop {
        let step_start = std::time::Instant::now();
        let finished = job.step(64);
        longest = longest.max(step_start.elapsed());
        if finished {
            break;
        }
        steps += 1;
        assert!(steps < 256);
    }
    eprintln!("ERC_TIMING shared_chain_job_longest_step_ms={:.3} steps={steps}", longest.as_secs_f64() * 1e3);
    assert_eq!(crate::schematic::wiring::linear_interface_visits(), 0);
    let job_report = job.take_report().unwrap();
    let expected = run(job_session.project().unwrap(), job_session.revision());
    assert_eq!(serde_json::to_vec(&job_report).unwrap(), serde_json::to_vec(&expected).unwrap());
}

/// Cold longest-chain-first regression test: when canonical pair-ID order visits the head of a
/// full-registry continuation chain FIRST (cache cold), each `CheckJob::step(1)` call still does
/// bounded work (at most 2 binary searches over `MAX_RECORDS = 4,096` => `<= 26` comparisons,
/// yielding on every continuation hop and cache-backfill write), preserves memoized O(P log R)
/// total lookups, and matches synchronous `erc::run` byte-for-byte.
#[test]
fn shared_net_cold_reverse_chain_bounds_work_per_step_unit() {
    // 1. Reverse-ordered 2,048-pair / 4,096-record chain: pair 0 starts cold 2,047 hops away.
    {
        let (base, pair, _, _) = usb_pair_fixture();
        let mut full = base.project().unwrap().clone();
        let snapshot = crate::board::update::capture_source(&full).unwrap();
        let active_template = full.net_registry.record(pair.positive).unwrap().clone();
        let retired_template = full.net_registry.record(pair.negative).unwrap().clone();
        let registry = Arc::make_mut(&mut full.net_registry);
        let records = Arc::make_mut(&mut registry.records);
        records.clear();
        let mut pairs = Vec::with_capacity(crate::nets::MAX_PAIRS);
        for index in 0..crate::nets::MAX_PAIRS {
            let positive = Uuid::from_u128(310_000 + (index * 2) as u128);
            let negative = Uuid::from_u128(310_001 + (index * 2) as u128);
            let pos_state = if index == 0 {
                State::Active {}
            } else {
                let prev = Uuid::from_u128(310_000 + ((index - 1) * 2) as u128);
                State::Retired { snapshot: snapshot.clone(), reason: Retirement::Merged, successors: vec![prev] }
            };
            records.push(Record {
                id: positive,
                generated_number: Some(1 + (index * 2) as u32),
                state: pos_state,
                ..(if index == 0 { active_template.clone() } else { retired_template.clone() })
            });
            records.push(Record {
                id: negative,
                generated_number: Some(2 + (index * 2) as u32),
                state: State::Retired { snapshot: snapshot.clone(), reason: Retirement::Removed, successors: Vec::new() },
                ..retired_template.clone()
            });
            // Assign pair IDs in reverse so the 2,047-hop cold head is visited first.
            pairs.push(Arc::new(Pair {
                id: Uuid::from_u128(410_000 + (crate::nets::MAX_PAIRS - 1 - index) as u128),
                positive,
                negative,
                name: format!("REV_{index:04}"),
                state: PairState::Active {},
            }));
        }
        records.sort_by_key(|r| r.id);
        pairs.sort_by_key(|p| p.id);
        registry.pairs = Arc::new(pairs);
        full.net_registry.validate_pairs().unwrap();

        let mut job_session = Session::default();
        job_session.open_snapshot(Arc::new(full));
        crate::schematic::wiring::reset_linear_interface_visits();
        let mut job = job_session.prepare_erc_job(&json!({})).unwrap();
        let mut phase2_steps = 0usize;
        let mut max_step_comparisons = 0usize;
        let mut total_phase2_comparisons = 0usize;
        loop {
            let in_phase2 = job.progress().stage == "Checking differential pairs";
            crate::nets::reset_record_lookup_comparisons();
            let finished = job.step(1);
            let comparisons = crate::nets::record_lookup_comparisons();
            if in_phase2 {
                phase2_steps += 1;
                max_step_comparisons = max_step_comparisons.max(comparisons);
                total_phase2_comparisons += comparisons;
                assert!(comparisons <= 26, "step {phase2_steps} exceeded 2 binary searches over 4,096 records: {comparisons}");
            }
            if finished {
                break;
            }
            assert!(phase2_steps < 16_384, "job did not terminate within bounded phase-2 steps");
        }
        assert_eq!(crate::schematic::wiring::linear_interface_visits(), 0);
        // Walking 2,047 hops + backfilling 2,048 cached entries across individual step(1) calls.
        assert!(phase2_steps >= 2 * crate::nets::MAX_PAIRS, "expected cold walk + backfill to yield per step, got {phase2_steps}");
        assert!(max_step_comparisons > 0 && max_step_comparisons <= 26, "unexpected max comparisons: {max_step_comparisons}");
        assert!(total_phase2_comparisons > 0 && total_phase2_comparisons <= 100_000, "expected memoized O(P log R), got {total_phase2_comparisons}");
        let job_report = job.take_report().unwrap();
        let expected = run(job_session.project().unwrap(), job_session.revision());
        assert_eq!(serde_json::to_vec(&job_report).unwrap(), serde_json::to_vec(&expected).unwrap());
        let dp = job_report.differential_pair().unwrap();
        assert_eq!(dp.total_pairs, crate::nets::MAX_PAIRS);
        assert_eq!(dp.total_findings, crate::nets::MAX_PAIRS * 2);
    }

    // 2. Full-MAX_RECORDS (4,093-hop) cold chain between 2 pairs so the shared-net finding is
    //    retained (not truncated) and verified in canonical `(pair, polarity)` order.
    {
        let (mut s, usb, _, _) = usb_pair_fixture();
        let b_n = add_net(&mut s, "B_N", 50_800_000);
        let mut full = s.project().unwrap().clone();
        let snapshot = crate::board::update::capture_source(&full).unwrap();
        let retired_template = full.net_registry.record(usb.positive).unwrap().clone();
        let chain_hops = crate::nets::MAX_RECORDS - full.net_registry.records.len();
        let registry = Arc::make_mut(&mut full.net_registry);
        let records = Arc::make_mut(&mut registry.records);
        let mut prev = usb.positive;
        for hop in 0..chain_hops {
            let id = Uuid::from_u128(500_000 + hop as u128);
            records.push(Record {
                id,
                generated_number: Some(100 + hop as u32),
                state: State::Retired { snapshot: snapshot.clone(), reason: Retirement::Merged, successors: vec![prev] },
                ..retired_template.clone()
            });
            prev = id;
        }
        let head = prev;
        records.sort_by_key(|r| r.id);
        assert_eq!(records.len(), crate::nets::MAX_RECORDS);
        let pair_a = Pair { id: Uuid::from_u128(9001), positive: head, negative: usb.negative, name: "A".into(), state: PairState::Active {} };
        let pair_b = Pair { id: Uuid::from_u128(9002), positive: usb.positive, negative: b_n, name: "B".into(), state: PairState::Active {} };
        registry.pairs = Arc::new(vec![Arc::new(pair_a.clone()), Arc::new(pair_b.clone())]);
        full.net_registry.validate_pairs().unwrap();

        let mut job_session = Session::default();
        job_session.open_snapshot(Arc::new(full));
        let mut job = job_session.prepare_erc_job(&json!({})).unwrap();
        let mut phase2_steps = 0usize;
        let mut max_step_comparisons = 0usize;
        loop {
            let in_phase2 = job.progress().stage == "Checking differential pairs";
            crate::nets::reset_record_lookup_comparisons();
            let finished = job.step(1);
            let comparisons = crate::nets::record_lookup_comparisons();
            if in_phase2 {
                phase2_steps += 1;
                max_step_comparisons = max_step_comparisons.max(comparisons);
                assert!(comparisons <= 26, "step {phase2_steps} exceeded 2 binary searches over 4,096 records: {comparisons}");
            }
            if finished {
                break;
            }
            assert!(phase2_steps < 16_384, "job did not terminate within bounded phase-2 steps");
        }
        assert!(phase2_steps >= 2 * chain_hops, "expected 4,093-hop walk + backfill to yield per step, got {phase2_steps}");
        assert!(max_step_comparisons > 0 && max_step_comparisons <= 26);
        let job_report = job.take_report().unwrap();
        let expected = run(job_session.project().unwrap(), job_session.revision());
        assert_eq!(serde_json::to_vec(&job_report).unwrap(), serde_json::to_vec(&expected).unwrap());
        let dp = job_report.differential_pair().unwrap();
        assert_eq!(dp.findings.len(), 1);
        assert_eq!(dp.shared_net_findings.len(), 1);
        let shared = &dp.shared_net_findings[0];
        assert_eq!((shared.net, shared.net_name.as_str()), (usb.positive, "USB_P"));
        assert_eq!(
            shared.pairs.iter().map(|m| (m.pair, m.pair_name.as_str(), m.polarity, m.member)).collect::<Vec<_>>(),
            [(pair_a.id, "A", MemberPolarity::Positive, head), (pair_b.id, "B", MemberPolarity::Positive, usb.positive)]
        );
    }
}

/// Regression test: when pair A's retired `positive` (`RetiredMerged` or `RetiredResolution`)
/// continues to pair A's own active `negative` while pair B also uses that net, canonical
/// `(pair.id, polarity)` order (`A (positive), A (negative) and B (positive)`) is preserved in
/// both `SharedNetFinding.pairs` and `SharedNetFinding.message` for sync and incremental ERC.
#[test]
fn shared_net_retired_positive_continuing_to_own_active_negative_preserves_canonical_order() {
    for reason in [Retirement::Merged, Retirement::Resolution] {
        let (mut s, usb, _, _) = usb_pair_fixture();
        let b_n = add_net(&mut s, "B_N", 50_800_000);
        let mut project = s.project().unwrap().clone();
        let snapshot = crate::board::update::capture_source(&project).unwrap();
        let template = project.net_registry.record(usb.positive).unwrap().clone();
        let a_pos = Uuid::from_u128(99_101);
        let b_pos = Uuid::from_u128(99_102);
        let registry = Arc::make_mut(&mut project.net_registry);
        let records = Arc::make_mut(&mut registry.records);
        for (index, id) in [(0u32, a_pos), (1u32, b_pos)] {
            records.push(Record {
                id,
                generated_number: Some(100 + index),
                state: State::Retired { snapshot: snapshot.clone(), reason, successors: vec![usb.negative] },
                ..template.clone()
            });
        }
        records.sort_by_key(|record| record.id);
        let pair_a = Pair { id: Uuid::from_u128(9401), positive: a_pos, negative: usb.negative, name: "A".into(), state: PairState::Active {} };
        let pair_b = Pair { id: Uuid::from_u128(9402), positive: b_pos, negative: b_n, name: "B".into(), state: PairState::Active {} };
        registry.pairs = Arc::new(vec![Arc::new(pair_a.clone()), Arc::new(pair_b.clone())]);
        project.net_registry.validate_pairs().unwrap();

        let mut job_session = Session::default();
        job_session.open_snapshot(Arc::new(project));
        let mut job = job_session.prepare_erc_job(&json!({})).unwrap();
        let mut steps = 0usize;
        while !job.step(1) {
            steps += 1;
            assert!(steps < 64);
        }
        let job_report = job.take_report().unwrap();
        let sync_report = run(job_session.project().unwrap(), job_session.revision());
        assert_eq!(serde_json::to_vec(&job_report).unwrap(), serde_json::to_vec(&sync_report).unwrap());

        let dp = sync_report.differential_pair().unwrap();
        assert_eq!(dp.findings.len(), 2);
        assert_eq!(dp.shared_net_findings.len(), 1, "{dp:?}");
        let finding = &dp.shared_net_findings[0];
        assert_eq!((finding.net, finding.net_name.as_str()), (usb.negative, "USB_N"));
        assert_eq!(
            finding.pairs.iter().map(|m| (m.pair, m.pair_name.as_str(), m.polarity, m.member)).collect::<Vec<_>>(),
            [
                (pair_a.id, "A", MemberPolarity::Positive, a_pos),
                (pair_a.id, "A", MemberPolarity::Negative, usb.negative),
                (pair_b.id, "B", MemberPolarity::Positive, b_pos),
            ]
        );
        assert_eq!(finding.message, "Net USB_N belongs to more than one differential pair: A (positive), A (negative) and B (positive).");
    }
}

/// Differential-pair missing-member findings participate in ERC waivers and `CheckJob` matches
/// `erc::run` byte-for-byte with both active and stale waivers.
#[test]
fn differential_pair_waivers_and_check_job_match_run() {
    let (mut s, pair, pos_label, neg_label) = usb_pair_fixture();
    s.apply(crate::net_labels::DELETE, &json!({"id":neg_label,"expected_revision":s.revision()})).unwrap();
    let key = format!("missing_negative_net/{}", pair.id);
    s.apply(waivers::WAIVE, &json!({"finding":{"key":key},"reason":"Single-ended test fixture","expected_revision":s.revision()})).unwrap();

    let direct = run(s.project().unwrap(), s.revision());
    assert_eq!(direct.total_findings, 0);
    assert_eq!(direct.differential_pair().unwrap().total_findings, 0);
    assert_eq!(direct.waived.len(), 1);
    assert_eq!(direct.stale_waivers.len(), 0);
    assert!(matches!(&direct.waived[0].finding, waivers::Finding::DifferentialPair(f) if f.key == key));

    let mut job = s.prepare_erc_job(&json!({})).unwrap();
    while !job.step(1) {}
    let job_report = job.take_report().unwrap();
    assert_eq!(serde_json::to_vec(&job_report).unwrap(), serde_json::to_vec(&direct).unwrap());

    // Deleting the remaining positive net changes the circuit behind the waiver, so the waiver becomes stale.
    s.apply(crate::net_labels::DELETE, &json!({"id":pos_label,"expected_revision":s.revision()})).unwrap();
    let changed = run(s.project().unwrap(), s.revision());
    assert_eq!(changed.waived.len(), 0);
    assert_eq!(changed.stale_waivers.len(), 1);
    assert_eq!(changed.stale_waivers[0].status, waivers::Stale::Changed);
    assert_eq!(changed.differential_pair().unwrap().total_findings, 2);

    let mut stale_job = s.prepare_erc_job(&json!({})).unwrap();
    while !stale_job.step(1) {}
    let stale_job_report = stale_job.take_report().unwrap();
    assert_eq!(serde_json::to_vec(&stale_job_report).unwrap(), serde_json::to_vec(&changed).unwrap());
}

/// Shared differential-pair net findings participate in ERC waivers and `CheckJob` matches
/// `erc::run` byte-for-byte with active and stale waivers.
#[test]
fn shared_net_waivers_and_check_job_match_run() {
    let (mut s, _, _, _) = usb_pair_fixture();
    let b_p = add_net(&mut s, "B_P", 50_800_000);
    let b_n = add_net(&mut s, "B_N", 76_200_000);
    let c_p = add_net(&mut s, "C_P", 101_600_000);
    let c_n = add_net(&mut s, "C_N", 127_000_000);
    let b_p_label = s.project().unwrap().net_labels().iter().find(|label| label.name == "B_P").unwrap().object_id();
    let c_p_label = s.project().unwrap().net_labels().iter().find(|label| label.name == "C_P").unwrap().object_id();
    for (id, name, pos, neg) in [("00000000-0000-0000-0000-000000009002", "B", b_p, b_n), ("00000000-0000-0000-0000-000000009003", "C", c_p, c_n)] {
        let params = json!({"pair":id,"name":name,"positive":pos,"negative":neg,"expected_revision":s.revision()});
        s.apply(crate::nets::CREATE_PAIR, &params).unwrap();
    }
    s.apply(
        crate::net_labels::SET,
        &json!({"id":b_p_label,"name":"USB_P","style":"local","x_nm":50_800_000,"y_nm":0,"expected_revision":s.revision()}),
    )
    .unwrap();

    let initial = run(s.project().unwrap(), s.revision());
    let key = initial.differential_pair().unwrap().shared_net_findings[0].key.clone();
    s.apply(waivers::WAIVE, &json!({"finding":{"key":key},"reason":"Intentional bus tie","expected_revision":s.revision()})).unwrap();

    let direct = run(s.project().unwrap(), s.revision());
    assert_eq!(direct.differential_pair().unwrap().shared_net_findings.len(), 0);
    assert_eq!(direct.differential_pair().unwrap().total_findings, 2);
    assert_eq!(direct.waived.len(), 1);
    assert_eq!(direct.stale_waivers.len(), 0);
    assert!(matches!(&direct.waived[0].finding, waivers::Finding::DifferentialPairSharedNet(f) if f.key == key));

    let mut job = s.prepare_erc_job(&json!({})).unwrap();
    while !job.step(1) {}
    let job_report = job.take_report().unwrap();
    assert_eq!(serde_json::to_vec(&job_report).unwrap(), serde_json::to_vec(&direct).unwrap());

    // Merging a third pair onto USB_P retires the waived merged net identity and allocates a new
    // one, so the old waiver becomes stale and the new shared-net finding counts again.
    s.apply(
        crate::net_labels::SET,
        &json!({"id":c_p_label,"name":"USB_P","style":"local","x_nm":101_600_000,"y_nm":0,"expected_revision":s.revision()}),
    )
    .unwrap();
    let changed = run(s.project().unwrap(), s.revision());
    assert_eq!(changed.waived.len(), 0);
    assert_eq!(changed.stale_waivers.len(), 1);
    assert_eq!(changed.stale_waivers[0].status, waivers::Stale::NotFound);
    assert_eq!(changed.differential_pair().unwrap().shared_net_findings.len(), 1);
}
