use super::*;
use pcbcraft_engine::{
    CONNECT_PINS, PLACE_SYMBOL, Session, SessionScope,
    erc::{self, ConflictSeverity, ConflictTable, ConnectionKind},
    hierarchy::Direction,
    persistence::{decode, decode_documents, encode_documents},
    schematic::ElectricalType,
};

const INPUT: ConnectionKind = ConnectionKind::Pin(ElectricalType::Input);
const OUTPUT: ConnectionKind = ConnectionKind::Pin(ElectricalType::Output);
const IF_OUT: ConnectionKind = ConnectionKind::Interface(Direction::Output);

/// Build a schematic editor with two op-amp outputs wired together: one `output:output` error
/// under the default conflict table.
fn driven_output_editor() -> Harness<'static, PcbApp> {
    let mut app = PcbApp::default();
    app.parts.open = false;
    app.properties_open = false;
    app.run("project.new", &json!({}));
    for x in [0, 50_800_000] {
        app.run(PLACE_SYMBOL, &json!({"definition":"op-amp","x_nm":x,"y_nm":0,"expected_revision":app.session.revision()}));
        assert!(app.message.is_none(), "{:?}", app.message);
    }
    let project = app.session.project().unwrap();
    let out = |index: usize| project.symbols()[index].terminals().into_iter().find(|pin| pin.number() == "OUT").unwrap().inspect();
    app.run(CONNECT_PINS, &json!({"from":out(0),"to":out(1),"expected_revision":app.session.revision()}));
    assert!(app.message.is_none(), "{:?}", app.message);
    for view in app.views.all_mut() {
        view.filters_open = false;
    }
    let mut h = Harness::builder().with_size(egui::vec2(1400., 900.)).build_ui_state(|ui, app: &mut PcbApp| app.frame(ui), app);
    h.run();
    h
}

fn open_erc(h: &mut Harness<'_, PcbApp>) {
    click(h, "Analyze");
    click(h, "Run electrical rules check");
}

fn open_conflict_table_tab(h: &mut Harness<'_, PcbApp>) {
    click(h, "Conflict table");
}

/// Clicking a cell cycles `error -> ok -> warning -> error` through the shared command, marks
/// the report stale on each edit, and rerunning ERC immediately reflects the updated table.
#[test]
fn conflict_table_click_cycles_severity_and_updates_erc_rerun() {
    let mut h = driven_output_editor();
    open_erc(&mut h);
    let (ran, status) = h.state().session.erc_report().unwrap();
    assert_eq!(status, erc::Status::Current);
    let net = ran.pin_conflict().unwrap().findings[0].net.clone();
    assert_eq!((ran.pin_conflict().unwrap().error_count, ran.pin_conflict().unwrap().warning_count), (1, 0));
    h.get_by_label_contains(&format!("error · output:output · {net}"));

    open_conflict_table_tab(&mut h);
    h.get_by_label("Customized cells: 0 (default)");
    assert!(h.get_by_label("Reset to defaults").accesskit_node().is_disabled());

    // 1. error -> ok (customized): report becomes stale; Run again clears pin conflicts.
    let before_rev = h.state().session.revision();
    click(&mut h, "Output × Output: error");
    assert_eq!(h.state().session.revision(), before_rev + 1);
    assert_eq!(h.state().session.project().unwrap().erc_pin_conflicts().get(OUTPUT, OUTPUT), ConflictSeverity::Ok);
    assert_eq!(h.state().session.erc_report().unwrap().1, erc::Status::Stale);
    h.get_by_label("Customized cells: 1");
    h.get_by_label("Output × Output: ok (customized)");
    h.get_by_label("The conflict table or schematic changed since this check. Run again to refresh.");
    assert!(!h.get_by_label("Reset to defaults").accesskit_node().is_disabled());

    click(&mut h, "Run again");
    let (after_ok, status) = h.state().session.erc_report().unwrap();
    assert_eq!(status, erc::Status::Current);
    assert_eq!(after_ok.pin_conflict().unwrap().total_findings, 0);
    h.get_by_label("Pin conflicts · Errors: 0 · Warnings: 0");

    // 2. ok -> warning (customized): Run again reports one warning with customized flag.
    open_conflict_table_tab(&mut h);
    click(&mut h, "Output × Output: ok (customized)");
    assert_eq!(h.state().session.project().unwrap().erc_pin_conflicts().get(OUTPUT, OUTPUT), ConflictSeverity::Warning);
    h.get_by_label("Output × Output: warning (customized)");
    click(&mut h, "Run again");
    let (after_warn, status) = h.state().session.erc_report().unwrap();
    assert_eq!(status, erc::Status::Current);
    let conflicts = after_warn.pin_conflict().unwrap();
    assert_eq!((conflicts.error_count, conflicts.warning_count), (0, 1));
    assert!(conflicts.findings[0].customized);
    h.get_by_label_contains(&format!("warning · output:output · {net}"));
    h.get_by_label_contains("· Customized rule");
    h.get_by_label("Pin conflicts · Errors: 0 · Warnings: 1");

    // 3. warning -> error (back to default): 0 customized cells and Reset disabled again.
    open_conflict_table_tab(&mut h);
    click(&mut h, "Output × Output: warning (customized)");
    assert!(h.state().session.project().unwrap().erc_pin_conflicts().is_default());
    h.get_by_label("Customized cells: 0 (default)");
    h.get_by_label("Output × Output: error");
    assert!(h.get_by_label("Reset to defaults").accesskit_node().is_disabled());
    click(&mut h, "Run again");
    let (after_err, _) = h.state().session.erc_report().unwrap();
    let conflicts = after_err.pin_conflict().unwrap();
    assert_eq!((conflicts.error_count, conflicts.warning_count), (1, 0));
    assert!(!conflicts.findings[0].customized);
    h.get_by_label_contains(&format!("error · output:output · {net}"));
    assert!(h.query_by_label_contains("· Customized rule").is_none());
}

/// Clicking an off-diagonal cell updates both symmetric coordinates in one undoable revision.
/// Undo restores the default table and Redo reapplies the change without altering wiring.
#[test]
fn conflict_table_edits_are_symmetric_and_undoable() {
    let mut h = driven_output_editor();
    open_erc(&mut h);
    open_conflict_table_tab(&mut h);
    let before = h.state().session.snapshot().unwrap();
    let revision = h.state().session.revision();

    h.get_by_label("Input × Output: ok");
    h.get_by_label("Output × Input: ok");
    click(&mut h, "Input × Output: ok");

    assert_eq!(h.state().session.revision(), revision + 1);
    assert_eq!(h.state().session.project().unwrap().erc_pin_conflicts().get(INPUT, OUTPUT), ConflictSeverity::Warning);
    assert_eq!(h.state().session.project().unwrap().erc_pin_conflicts().get(OUTPUT, INPUT), ConflictSeverity::Warning);
    h.get_by_label("Input × Output: warning (customized)");
    h.get_by_label("Output × Input: warning (customized)");
    h.get_by_label("Customized cells: 1");

    // Undo restores the default table; Redo reapplies it.
    h.state_mut().run("edit.undo", &json!({}));
    h.run();
    assert!(h.state().session.project().unwrap().erc_pin_conflicts().is_default());
    assert_same_content(&before, &h.state().session.snapshot().unwrap());
    h.get_by_label("Input × Output: ok");
    h.get_by_label("Output × Input: ok");
    h.get_by_label("Customized cells: 0 (default)");

    h.state_mut().run("edit.redo", &json!({}));
    h.run();
    assert_eq!(h.state().session.project().unwrap().erc_pin_conflicts().get(INPUT, OUTPUT), ConflictSeverity::Warning);
    h.get_by_label("Input × Output: warning (customized)");
    h.get_by_label("Output × Input: warning (customized)");
}

/// Reset to defaults restores all customized cells in one undoable step, and Undo brings back
/// the entire prior set of customizations.
#[test]
fn conflict_table_reset_to_defaults_is_one_undoable_step() {
    let mut h = driven_output_editor();
    open_erc(&mut h);
    open_conflict_table_tab(&mut h);

    click(&mut h, "Output × Output: error");
    click(&mut h, "Input × Output: ok");
    assert_eq!(h.state().session.project().unwrap().erc_pin_conflicts().overrides().len(), 2);
    h.get_by_label("Customized cells: 2");
    assert!(!h.get_by_label("Reset to defaults").accesskit_node().is_disabled());

    let before_reset_rev = h.state().session.revision();
    click(&mut h, "Reset to defaults");
    assert_eq!(h.state().session.revision(), before_reset_rev + 1);
    assert!(h.state().session.project().unwrap().erc_pin_conflicts().is_default());
    h.get_by_label("Customized cells: 0 (default)");
    h.get_by_label("Output × Output: error");
    h.get_by_label("Input × Output: ok");
    assert!(h.get_by_label("Reset to defaults").accesskit_node().is_disabled());

    // One Undo restores both customized cells.
    h.state_mut().run("edit.undo", &json!({}));
    h.run();
    let table = h.state().session.project().unwrap().erc_pin_conflicts();
    assert_eq!(table.overrides().len(), 2);
    assert_eq!(table.get(OUTPUT, OUTPUT), ConflictSeverity::Ok);
    assert_eq!(table.get(INPUT, OUTPUT), ConflictSeverity::Warning);
    h.get_by_label("Customized cells: 2");
}

/// All 16 connection kinds (11 pin types and 5 hierarchical interface directions) render
/// interactive cells, including interface-interface cells, and hovering shows the default reason.
#[test]
fn conflict_table_renders_all_sixteen_connection_kinds_and_tooltips() {
    let mut h = driven_output_editor();
    h.ctx.global_style_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });
    open_erc(&mut h);
    open_conflict_table_tab(&mut h);

    let default_table = ConflictTable::default();
    for row in ConnectionKind::ALL {
        let diag = default_table.get(row, row);
        let label = crate::erc_conflict_table::cell_label(row, row, diag, false);
        h.get_by_role_and_label(egui::Role::Button, label.as_str());
    }

    // Interface-to-interface cell cycles like pin-to-pin cells.
    click(&mut h, "Interface output × Interface output: error");
    assert_eq!(h.state().session.project().unwrap().erc_pin_conflicts().get(IF_OUT, IF_OUT), ConflictSeverity::Ok);
    h.get_by_label("Interface output × Interface output: ok (customized)");

    // Hovering a cell displays its canonical key and documented default rationale.
    let cell_rect = h.get_by_label("Output × Output: error").rect();
    h.hover_at(cell_rect.center());
    h.run_steps(3);
    let reason = ConflictTable::default_reason(OUTPUT, OUTPUT).unwrap();
    h.get_by_label("Key: output:output");
    h.get_by_label(reason);
}

/// GUI and live MCP read and edit the exact same effective per-project conflict table, including
/// after saving and reopening the project; modal blocking keeps `erc::REPORT` open and refuses
/// mutations until the dialog closes.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn conflict_table_gui_and_live_mcp_share_effective_table_across_save_and_reopen() {
    let mut h = driven_output_editor();
    open_erc(&mut h);
    open_conflict_table_tab(&mut h);
    let ctx = h.ctx.clone();
    let call = |h: &mut Harness<'static, PcbApp>, command: &str, params: Value| {
        let request = json!({"method":"engine.execute","params":{"command":command,"params":params,"inspect":false}});
        let mut editor = crate::live_control::LiveEditor { app: h.state_mut(), ctx: &ctx };
        pcbcraft_mcp::live::call_editor(&mut editor, &request)
    };

    // Modal contract stays intact on the Conflict table tab.
    let report = call(&mut h, erc::REPORT, json!({})).unwrap();
    assert_eq!(report["status"], "current");
    let open_rev = h.state().session.revision();
    let params = json!({"cell":"output:output","severity":"warning","expected_revision":open_rev});
    let blocked = call(&mut h, erc::SET_PIN_CONFLICT, params).unwrap_err();
    assert_eq!(blocked.code(), "unavailable");
    assert!(blocked.message().contains("dialog:no_connect_check:close"), "{blocked}");

    // Close dialog, edit via live MCP, reopen dialog -> GUI sees MCP's exact override.
    click(&mut h, "Close");
    assert!(matches!(h.state().dialog, Dialog::None));
    let rev = h.state().session.revision();
    call(&mut h, erc::SET_PIN_CONFLICT, json!({"cell":"output:output","severity":"warning","expected_revision":rev})).unwrap();

    open_erc(&mut h);
    let (ran, _) = h.state().session.erc_report().unwrap();
    assert_eq!((ran.pin_conflict().unwrap().error_count, ran.pin_conflict().unwrap().warning_count), (0, 1));
    open_conflict_table_tab(&mut h);
    h.get_by_label("Customized cells: 1");
    h.get_by_label("Output × Output: warning (customized)");

    // Cycle the cell in the GUI: warning -> error (default) -> ok (customized).
    click(&mut h, "Output × Output: warning (customized)"); // back to error (default)
    click(&mut h, "Output × Output: error"); // now ok (customized)
    h.get_by_label("Output × Output: ok (customized)");
    click(&mut h, "Close");

    // Live MCP sees the GUI edit immediately on ERC rerun.
    let mcp_run = call(&mut h, erc::RUN, json!({})).unwrap();
    let mcp_rules = mcp_run["erc_report"]["rules"].as_array().unwrap();
    let mcp_conflicts = mcp_rules.iter().find(|rule| rule["rule"] == "pin_conflict").unwrap();
    let mcp_findings = mcp_conflicts["result"]["pin_conflict_check"]["findings"].as_array().unwrap();
    assert!(mcp_findings.is_empty(), "{mcp_findings:?}");

    // Save and reopen into a fresh editor: both GUI grid and live MCP see the saved override.
    let saved = encode_documents(h.state().session.snapshot().unwrap()).unwrap();
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(reopened.erc_pin_conflicts().get(OUTPUT, OUTPUT), ConflictSeverity::Ok);

    let mut fresh = PcbApp::default();
    fresh.parts.open = false;
    fresh.properties_open = false;
    fresh.session.open_snapshot(reopened);
    fresh.views.sync(&fresh.session);
    for view in fresh.views.all_mut() {
        view.filters_open = false;
    }
    let mut h2 = Harness::builder().with_size(egui::vec2(1400., 900.)).build_ui_state(|ui, app: &mut PcbApp| app.frame(ui), fresh);
    h2.run();

    let ctx2 = h2.ctx.clone();
    let mcp_reopened = {
        let request = json!({"method":"engine.execute","params":{"command":erc::RUN,"params":{},"inspect":false}});
        let mut editor = crate::live_control::LiveEditor { app: h2.state_mut(), ctx: &ctx2 };
        pcbcraft_mcp::live::call_editor(&mut editor, &request).unwrap()
    };
    let reopened_rules = mcp_reopened["erc_report"]["rules"].as_array().unwrap();
    let reopened_conflicts = reopened_rules.iter().find(|rule| rule["rule"] == "pin_conflict").unwrap();
    assert!(reopened_conflicts["result"]["pin_conflict_check"]["findings"].as_array().unwrap().is_empty());

    open_erc(&mut h2);
    h2.get_by_label("Pin conflicts · Errors: 0 · Warnings: 0");
    open_conflict_table_tab(&mut h2);
    h2.get_by_label("Customized cells: 1");
    h2.get_by_label("Output × Output: ok (customized)");
}

/// Read-only sessions and dialogs with no open schematic view disable edits and stay open.
#[test]
fn conflict_table_disables_edits_when_read_only_or_without_schematic_view() {
    // 1. Read-only session.
    let base = driven_output_editor();
    let snapshot = base.state().session.snapshot().unwrap();
    let mut reader = PcbApp::default();
    reader.parts.open = false;
    reader.properties_open = false;
    reader.session = Session::with_scope(SessionScope::ReadOnly);
    reader.session.open_snapshot(snapshot);
    reader.views.sync(&reader.session);
    for view in reader.views.all_mut() {
        view.filters_open = false;
    }
    let mut h = Harness::builder().with_size(egui::vec2(1400., 900.)).build_ui_state(|ui, app: &mut PcbApp| app.frame(ui), reader);
    h.run();
    open_erc(&mut h);
    open_conflict_table_tab(&mut h);
    h.get_by_label("This session is read-only. You can inspect the conflict table but not edit it.");
    assert!(h.get_by_label("Output × Output: error").accesskit_node().is_disabled());
    assert!(h.get_by_label("Reset to defaults").accesskit_node().is_disabled());
    let before = h.state().session.snapshot().unwrap();
    h.get_by_label("Output × Output: error").click();
    h.run();
    assert!(Arc::ptr_eq(&before, &h.state().session.snapshot().unwrap()));
    assert!(matches!(h.state().dialog, Dialog::NoConnects(_)));

    // 2. No schematic view available.
    let mut h = driven_output_editor();
    open_erc(&mut h);
    open_conflict_table_tab(&mut h);
    h.state_mut().views.active.library = Some(Default::default());
    h.run();
    h.get_by_label("Open a schematic view to edit the conflict table or run ERC.");
    assert!(h.get_by_label("Output × Output: error").accesskit_node().is_disabled());
    assert!(h.get_by_label("Reset to defaults").accesskit_node().is_disabled());
    assert!(h.get_by_label("Run again").accesskit_node().is_disabled());
    assert!(matches!(h.state().dialog, Dialog::NoConnects(_)));
}

/// Legacy single-file projects without current split-document storage refuse table edits
/// through the shared command, display the error inside the dialog, and keep state untouched.
#[test]
fn conflict_table_refuses_legacy_storage_cleanly_without_mutation() {
    let legacy = decode(include_bytes!("../../tests/fixtures/two-resistors.pc")).unwrap();

    let mut app = PcbApp::default();
    app.parts.open = false;
    app.properties_open = false;
    app.session.open_snapshot(legacy);
    app.views.sync(&app.session);
    for view in app.views.all_mut() {
        view.filters_open = false;
    }
    let mut h = Harness::builder().with_size(egui::vec2(1400., 900.)).build_ui_state(|ui, app: &mut PcbApp| app.frame(ui), app);
    h.run();
    open_erc(&mut h);
    open_conflict_table_tab(&mut h);

    let before = h.state().session.snapshot().unwrap();
    let revision = h.state().session.revision();
    assert!(!h.state().session.available("edit.undo"));
    assert!(!h.state().session.available("edit.redo"));
    click(&mut h, "Output × Output: error");

    assert!(matches!(h.state().dialog, Dialog::NoConnects(_)));
    h.get_by_label("A project pin-conflict table requires current project storage.");
    assert!(Arc::ptr_eq(&before, &h.state().session.snapshot().unwrap()));
    assert_eq!(h.state().session.revision(), revision);
    assert!(!h.state().session.available("edit.undo"));
    assert!(!h.state().session.available("edit.redo"));
    assert!(h.state().session.project().unwrap().erc_pin_conflicts().is_default());
}

/// The conflict table renders cleanly in both dark and light themes and stays bounded across
/// desktop and compact viewport widths.
#[test]
fn conflict_table_renders_in_dark_and_light_themes_and_compact_widths() {
    let mut h = driven_output_editor();
    open_erc(&mut h);
    open_conflict_table_tab(&mut h);

    for dark in [true, false] {
        pcbcraft_chrome::theme::apply(&h.ctx, dark);
        for (width, height) in [(1400., 900.), (700., 600.), (420., 600.)] {
            h.set_size(egui::vec2(width, height));
            h.run_steps(2);
            h.get_by_label("Electrical rules check");
            h.get_by_label("Customized cells: 0 (default)");
            let close = h.get_by_label("Close").rect();
            assert!(close.right() <= width + 1.0, "Close overflows at {width}x{height} (dark={dark}): {close:?}");
        }
    }
    pcbcraft_chrome::theme::apply(&h.ctx, true);
}
