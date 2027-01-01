//! Live placement length-limit guide drawn on the PCB canvas, with per-view Show length guide
//! and Octilinear length guide switches shared by View > Display, live MCP, and editor inspection.

use super::*;
use pcbcraft_engine::{board::length_guide::Metric, nets::intent, persistence::encode_documents, schematic::Point};

/// Run an engine or window command through the live editor dispatcher.
fn command(h: &mut Harness<'_, PcbApp>, id: &str, params: Value) -> Result<Value, String> {
    let ctx = h.ctx.clone();
    let answer = pcbcraft_mcp::live::call_editor(
        &mut crate::live_control::LiveEditor { app: h.state_mut(), ctx: &ctx },
        &json!({"method": "engine.execute", "params": {"command": id, "params": params}}),
    );
    answer.map_err(|error| error.to_string())
}

/// Author a 30 mm maximum net length limit on the single connected net of `board_ratsnest::board(true)`.
/// Returns `(far_pad_center, near_footprint_id, near_pad_offset)`.
fn setup_30mm_limit(h: &mut Harness<'_, PcbApp>) -> (Point, String, Point) {
    let first_symbol = h.state().session.project().unwrap().symbols()[0].id();
    let rev = h.state().session.revision();
    command(h, pcbcraft_engine::nets::PROMOTE, json!({"anchor": {"symbol": first_symbol, "terminal": "1"}, "expected_revision": rev})).unwrap();
    let (address, far_pad, fp2_id, near_offset) = {
        let project = h.state().session.project().unwrap();
        let board = project.board_view(project.board_target().unwrap()).unwrap();
        let mut fps: Vec<_> = board.footprints().collect();
        fps.sort_by_key(|f| f.position.x_nm);
        let far_pad = fps[0].pads.iter().find(|p| p.net_membership.is_some()).unwrap().center;
        let near_pad = fps[1].pads.iter().find(|p| p.net_membership.is_some()).unwrap().center;
        let near_offset = Point { x_nm: near_pad.x_nm - fps[1].position.x_nm, y_nm: near_pad.y_nm - fps[1].position.y_nm };
        let registry = project.inspect_net_registry().unwrap();
        let net_id = registry["nets"].as_array().unwrap()[0]["id"].clone();
        assert!(net_id.is_string(), "promoted net must have a persistent UUID: {registry}");
        let address = json!({"project": project.id(), "scope": registry["scope"], "net": net_id});
        (address, far_pad, fps[1].id.clone(), near_offset)
    };
    let rev = h.state().session.revision();
    command(
        h,
        intent::SET,
        json!({
            "version": intent::CONTRACT_VERSION,
            "expected_revision": rev,
            "target": {"kind": "net", "address": address},
            "intent": {"max_length_nm": 30_000_000},
        }),
    )
    .unwrap();
    h.run();
    (far_pad, fp2_id, near_offset)
}

/// Closed guide outline polygons painted on the PCB canvas in the latest frame matching `pass`.
fn guide_polygons(h: &Harness<'_, PcbApp>, pass: bool) -> Vec<Vec<egui::Pos2>> {
    let canvas = h.get_by_label("PCB canvas").rect();
    let expected = pcbcraft_chrome::board::length_guide_stroke(pass);
    h.output()
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Path(path)
                if shape.clip_rect == canvas
                    && path.closed
                    && path.stroke.width == expected.width
                    && path.stroke.color == egui::epaint::ColorMode::Solid(expected.color) =>
            {
                Some(path.points.clone())
            }
            _ => None,
        })
        .collect()
}

/// All painted length-guide indicator badge texts on the PCB canvas in the latest frame.
fn guide_labels(h: &Harness<'_, PcbApp>) -> Vec<String> {
    let canvas = h.get_by_label("PCB canvas").rect();
    h.output()
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if canvas.contains(text.pos) && text.galley.job.text.starts_with("Length ") => Some(text.galley.job.text.clone()),
            _ => None,
        })
        .collect()
}

/// The only failing pair sorts after 64 passing pairs. Neither the query nor the canvas may
/// present a partial intersection as a successful placement.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn authored_pair_overflow_never_draws_a_passing_prefix() {
    let mut h = super::board_ratsnest::connected_board(true, 66);
    let (_, target, _) = setup_30mm_limit(&mut h);
    let last = {
        let project = h.state().session.project().unwrap();
        let board = project.board_view(project.board_target().unwrap()).unwrap();
        let mut far: Vec<_> = board.footprints().filter(|fp| fp.id != target).collect();
        far.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(far.len(), 65);
        assert!(far.iter().all(|fp| (fp.position.x_nm - 10_000_000).abs() + fp.position.y_nm.abs() < 30_000_000));
        far.last().unwrap().id.clone()
    };
    let revision = h.state().session.revision();
    command(
        &mut h,
        pcbcraft_engine::SET_FOOTPRINT_TRANSFORM,
        json!({"footprint":last,"x_nm":80_000_000,"y_nm":0,"rotation":0,"expected_revision":revision}),
    )
    .unwrap();
    let project = h.state().session.project().unwrap();
    let board = project.board_view(project.board_target().unwrap()).unwrap();
    assert_eq!(board.footprint(&last).unwrap().position.x_nm, 80_000_000);
    for metric in [Metric::Manhattan, Metric::Octilinear] {
        let report = board.placement_length_guide(&target, metric, None).unwrap();
        assert_eq!(report.status, pcbcraft_engine::board::length_guide::GuideStatus::TooManyLimits);
        assert!(!report.pass);
        assert!(report.region.is_none() && report.min_margin_nm.is_none() && report.limits.is_empty());
    }
    h.state_mut().views.active.camera.center_on(Point { x_nm: 10_000_000, y_nm: 0 });
    h.state_mut().views.active.board.selection.clear();
    h.state_mut().views.active.board.selection.insert(target);
    h.run();
    assert_eq!(guide_labels(&h), ["Length unavailable (too many limits)"]);
    assert!(guide_polygons(&h, true).is_empty() && guide_polygons(&h, false).is_empty());
}

/// Pick a row of the View tab's Display menu.
fn display_menu(h: &mut Harness<'_, PcbApp>, label: &str) {
    click(h, "Display menu");
    click(h, label);
}

/// Fixture: a part with one connection limited to 30 mm: the drawn area's edge lies 30 mm
/// (Manhattan or octilinear, as set) from the far pin, and moving the part outside it turns
/// the indicator to fail.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn drawn_30mm_region_edges_and_live_drag_pass_to_fail() {
    let mut h = super::board_ratsnest::board(true);
    let (far_pad, fp2_id, near_offset) = setup_30mm_limit(&mut h);
    let limit_nm = 30_000_000_i64;
    let bytes = encode_documents(h.state().session.snapshot().unwrap()).unwrap();

    let expected_center = Point { x_nm: far_pad.x_nm - near_offset.x_nm, y_nm: far_pad.y_nm - near_offset.y_nm };
    // Frame the full 30 mm feasible region and +40 mm drag destination inside the canvas.
    h.state_mut().views.active.camera.set_zoom(0.8);
    h.state_mut().views.active.camera.center_on(expected_center);
    // Select footprint 2 so the guide draws at its current pose (10 mm away -> passing).
    h.state_mut().views.active.board.selection.clear();
    h.state_mut().views.active.board.selection.insert(fp2_id.clone());
    h.run();

    let canvas = h.get_by_label("PCB canvas").rect();

    // Manhattan (default): 4-vertex diamond with vertices at exact 30 mm L1 from far_pad.
    let manhattan_polys = guide_polygons(&h, true);
    assert_eq!(manhattan_polys.len(), 1, "Manhattan passing polygon is drawn");
    assert_eq!(manhattan_polys[0].len(), 4, "Manhattan region is a 4-vertex diamond");
    for &screen_pt in &manhattan_polys[0] {
        let board_pt = h.state().views.active.camera.unsnapped(screen_pt, canvas);
        let near_at_vertex = Point { x_nm: board_pt.x_nm + near_offset.x_nm, y_nm: board_pt.y_nm + near_offset.y_nm };
        let l1 = (near_at_vertex.x_nm - far_pad.x_nm).abs() + (near_at_vertex.y_nm - far_pad.y_nm).abs();
        assert!((l1 - limit_nm).abs() < 200_000, "drawn Manhattan vertex should lie 30 mm from far pin (got {l1} nm)");
    }
    let labels = guide_labels(&h);
    assert_eq!(labels.len(), 1);
    assert!(labels[0].starts_with("Length OK"), "expected passing indicator, got {:?}", labels);

    // Switch to octilinear via View > Display > Octilinear length guide: 8-vertex octagon at 30 mm.
    click(&mut h, "View");
    display_menu(&mut h, "Octilinear length guide");
    assert_eq!(h.state().views.active.board.length_guide_metric(), Metric::Octilinear);
    let octi_polys = guide_polygons(&h, true);
    assert_eq!(octi_polys.len(), 1, "Octilinear passing polygon is drawn");
    assert_eq!(octi_polys[0].len(), 8, "Octilinear region is an 8-vertex octagon");
    let sqrt2_minus_1 = std::f64::consts::SQRT_2 - 1.0;
    for &screen_pt in &octi_polys[0] {
        let board_pt = h.state().views.active.camera.unsnapped(screen_pt, canvas);
        let near_at_vertex = Point { x_nm: board_pt.x_nm + near_offset.x_nm, y_nm: board_pt.y_nm + near_offset.y_nm };
        let dx = (near_at_vertex.x_nm - far_pad.x_nm).abs() as f64;
        let dy = (near_at_vertex.y_nm - far_pad.y_nm).abs() as f64;
        let octi_dist = dx.max(dy) + sqrt2_minus_1 * dx.min(dy);
        assert!((octi_dist - limit_nm as f64).abs() < 200_000.0, "drawn octilinear vertex should lie 30 mm from far pin (got {octi_dist} nm)");
    }

    // Move footprint 2 outside the 30 mm region (to +40 mm) while dragging: indicator flips to FAIL.
    let canvas = h.get_by_label("PCB canvas").rect();
    let fp2_pos = {
        let project = h.state().session.project().unwrap();
        project.board_view(project.board_target().unwrap()).unwrap().footprint(&fp2_id).unwrap().position
    };
    let start_screen = h.state().views.active.camera.screen(fp2_pos, canvas);
    h.hover_at(start_screen);
    h.run();
    h.key_press(Key::M);
    h.run();
    assert!(h.state().views.active.board.draft.is_some(), "footprint move draft is active");
    let outside_pos = Point { x_nm: expected_center.x_nm + 40_000_000, y_nm: expected_center.y_nm };
    let outside_screen = h.state().views.active.camera.screen(outside_pos, canvas);
    h.hover_at(outside_screen);
    h.run();
    assert!(guide_polygons(&h, true).is_empty(), "passing stroke disappears when outside 30 mm");
    assert_eq!(guide_polygons(&h, false).len(), 1, "failing stroke appears when outside 30 mm");
    let fail_labels = guide_labels(&h);
    assert_eq!(fail_labels.len(), 1);
    assert!(fail_labels[0].starts_with("Length FAIL"), "expected FAIL indicator outside 30 mm, got {:?}", fail_labels);

    // Escape cancels the move and returns the indicator to OK without mutating saved bytes.
    h.key_press(Key::Escape);
    h.run();
    assert_eq!(guide_polygons(&h, true).len(), 1);
    assert!(guide_labels(&h)[0].starts_with("Length OK"));
    assert_eq!(encode_documents(h.state().session.snapshot().unwrap()).unwrap(), bytes);
}

/// Show length guide and metric selection are view-local, persist across saved view state,
/// and work through View > Display, `view.set_length_guide`, and `inspect_editor`.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn length_guide_display_controls_and_window_command() {
    let mut h = super::board_ratsnest::board(true);
    let (_, fp2_id, _) = setup_30mm_limit(&mut h);
    let bytes = encode_documents(h.state().session.snapshot().unwrap()).unwrap();
    h.state_mut().views.active.board.selection.clear();
    h.state_mut().views.active.board.selection.insert(fp2_id);
    h.run();

    assert_eq!(guide_labels(&h).len(), 1);
    click(&mut h, "View");
    display_menu(&mut h, "Show length guide");
    assert!(guide_labels(&h).is_empty(), "hiding length guide suppresses overlay");
    assert!(!h.state().views.active.board.length_guide_visible());

    let view = h.state().views.active.id().0;
    let inspect = crate::window_commands::inspect_editor(h.state());
    let board = inspect["views"].as_array().unwrap().iter().find(|v| v["workspace"] == "board").unwrap();
    assert_eq!(board["board"]["length_guide_visible"], json!(false));
    assert_eq!(board["board"]["length_guide_metric"], json!("manhattan"));

    command(&mut h, "view.set_length_guide", json!({"view": view, "visible": true, "metric": "octilinear"})).unwrap();
    h.run();
    assert_eq!(guide_polygons(&h, true).len(), 1);
    assert_eq!(guide_polygons(&h, true)[0].len(), 8);

    let saved = h.state().views.active.saved_state(&h.state().session).unwrap();
    let mut restored = crate::editor_view::EditorView::from_state(ViewId(99), &saved, &h.state().session);
    restored.sync(&h.state().session);
    assert!(restored.board.length_guide_visible());
    assert_eq!(restored.board.length_guide_metric(), Metric::Octilinear);

    assert!(command(&mut h, "view.set_length_guide", json!({"view": view})).is_err(), "at least one parameter is required");
    assert_eq!(encode_documents(h.state().session.snapshot().unwrap()).unwrap(), bytes);
}

/// F1 regression on canvas and query: splitting a baselined four-terminal net with an active
/// maximum leaves the board update pending. Both pending-only and pending-plus-passing-maximum
/// must display the unavailable badge with no polygon on the canvas (never `Length OK` or a
/// partial region), while unrelated footprints keep showing their own passing guide.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn pending_board_update_draws_unavailable_badge_without_partial_region() {
    let mut h = super::board_ratsnest::connected_board(false, 4);

    // Add R5 on a separate schematic row and connect R2 terminal 2 to R5 terminal 1 on a second
    // independent net, then initialize the baseline once so both nets are accepted on the board.
    let syms_before: Vec<String> = h.state().session.project().unwrap().symbols().iter().map(|s| s.id()).collect();
    let rev = h.state().session.revision();
    command(&mut h, pcbcraft_engine::PLACE_SYMBOL, json!({"definition":"resistor","x_nm":10_000_000,"y_nm":25_400_000,"expected_revision":rev}))
        .unwrap();
    let sym5 = h.state().session.project().unwrap().symbols().last().unwrap().id();
    let rev = h.state().session.revision();
    command(
        &mut h,
        pcbcraft_engine::PLACE_FOOTPRINT,
        json!({"symbol":sym5,"definition":"resistor-0402","mapping":{"1":"2","2":"1"},"x_nm":20_000_000,"y_nm":0,"expected_revision":rev}),
    )
    .unwrap();
    let rev = h.state().session.revision();
    command(
        &mut h,
        pcbcraft_engine::CONNECT_PINS,
        json!({"from":{"symbol":syms_before[1],"terminal":"2"},"to":{"symbol":sym5,"terminal":"1"},"expected_revision":rev}),
    )
    .unwrap();
    let rev = h.state().session.revision();
    command(&mut h, pcbcraft_engine::board::update::INITIALIZE_BASELINE, json!({"expected_revision":rev})).unwrap();
    h.run();

    // Ensure both nets are promoted and look up each persistent UUID from its schematic terminal.
    let rev = h.state().session.revision();
    command(&mut h, pcbcraft_engine::nets::PROMOTE, json!({"anchor": {"symbol": syms_before[0], "terminal": "1"}, "expected_revision": rev}))
        .unwrap();
    let rev = h.state().session.revision();
    command(&mut h, pcbcraft_engine::nets::PROMOTE, json!({"anchor": {"symbol": sym5, "terminal": "1"}, "expected_revision": rev})).unwrap();
    let net_id_for = |project: &pcbcraft_engine::Project, symbol: &str, terminal: &str| -> String {
        let pin = pcbcraft_engine::schematic::Terminal::parse(&json!({"symbol": symbol, "terminal": terminal})).unwrap();
        let target =
            project.net_class_target_for_endpoint(project.sheet_target(), pcbcraft_engine::schematic::WireEndpoint::Terminal(pin)).unwrap().unwrap();
        let anchor = match target {
            pcbcraft_engine::nets::ClassTarget::Derived { anchor } => json!(anchor),
            pcbcraft_engine::nets::ClassTarget::Persistent { net, .. } => return net.to_string(),
        };
        let registry = project.inspect_net_registry().unwrap();
        registry["nets"].as_array().unwrap().iter().find(|row| row["anchor"] == anchor).and_then(|row| row["id"].as_str()).unwrap().to_owned()
    };
    let (first_net_id, first_addr, second_addr, fp2_id, fp5_id, middle_wire) = {
        let project = h.state().session.project().unwrap();
        let board = project.board_view(project.board_target().unwrap()).unwrap();
        let mut fps: Vec<_> = board.footprints().collect();
        fps.sort_by_key(|f| f.position.x_nm);
        let fp2_id = fps[1].id.clone();
        let fp5_id = fps.iter().find(|fp| fp.position.x_nm == 20_000_000).unwrap().id.clone();
        let registry = project.inspect_net_registry().unwrap();
        let first_net_id = net_id_for(project, &syms_before[0], "1");
        let second_net_id = net_id_for(project, &sym5, "1");
        assert_ne!(first_net_id, second_net_id);
        let first_addr = json!({"project": project.id(), "scope": registry["scope"], "net": first_net_id});
        let second_addr = json!({"project": project.id(), "scope": registry["scope"], "net": second_net_id});
        let middle_wire = project.wires()[1].id();
        (first_net_id, first_addr, second_addr, fp2_id, fp5_id, middle_wire)
    };

    // Author a 30 mm maximum length limit on the four-terminal net before splitting it.
    let rev = h.state().session.revision();
    command(
        &mut h,
        intent::SET,
        json!({
            "version": intent::CONTRACT_VERSION,
            "expected_revision": rev,
            "target": {"kind": "net", "address": first_addr},
            "intent": {"max_length_nm": 30_000_000},
        }),
    )
    .unwrap();

    // Split the baselined four-terminal net into {R1, R2} (UUID-retaining, Active) and {R3, R4},
    // leaving the board update pending.
    let rev = h.state().session.revision();
    command(&mut h, pcbcraft_engine::DELETE_WIRE, json!({"wire": middle_wire, "expected_revision": rev})).unwrap();
    let registry_after_split = h.state().session.project().unwrap().inspect_net_registry().unwrap();
    let first_record = registry_after_split["records"].as_array().unwrap().iter().find(|r| r["id"] == first_net_id).unwrap();
    assert_eq!(first_record["state"]["kind"], "active");
    h.state_mut().views.active.camera.set_zoom(0.8);
    h.state_mut().views.active.camera.center_on(Point { x_nm: 10_000_000, y_nm: 0 });
    h.state_mut().views.active.board.selection.clear();
    h.state_mut().views.active.board.selection.insert(fp2_id.clone());
    h.run();

    // 1. Pending-only maximum on R2: unavailable badge, no polygons, query reports unavailable.
    assert_eq!(guide_labels(&h), ["Length unavailable (board update pending)"]);
    assert!(guide_polygons(&h, true).is_empty() && guide_polygons(&h, false).is_empty());
    let q1 = command(&mut h, pcbcraft_engine::board::length_guide::PLACEMENT_LENGTH_GUIDE, json!({"footprint": fp2_id})).unwrap();
    assert_eq!(q1["placement_length_guide"]["status"], "unavailable");
    assert_eq!(q1["placement_length_guide"]["pass"], false);
    assert!(q1["placement_length_guide"]["region"].is_null());

    // 2. Add a passing mapped maximum on R2's second net: R2 must STILL show unavailable with no polygon.
    let rev = h.state().session.revision();
    command(
        &mut h,
        intent::SET,
        json!({
            "version": intent::CONTRACT_VERSION,
            "expected_revision": rev,
            "target": {"kind": "net", "address": second_addr},
            "intent": {"max_length_nm": 30_000_000},
        }),
    )
    .unwrap();
    h.run();
    assert_eq!(guide_labels(&h), ["Length unavailable (board update pending)"]);
    assert!(guide_polygons(&h, true).is_empty() && guide_polygons(&h, false).is_empty());
    let q2 = command(&mut h, pcbcraft_engine::board::length_guide::PLACEMENT_LENGTH_GUIDE, json!({"footprint": fp2_id})).unwrap();
    assert_eq!(q2["placement_length_guide"]["status"], "unavailable");
    assert_eq!(q2["placement_length_guide"]["pass"], false);
    assert!(q2["placement_length_guide"]["region"].is_null());

    // 3. Unrelated footprint R5 (carrying only the passing mapped net) still draws Length OK and its polygon.
    h.state_mut().views.active.board.selection.clear();
    h.state_mut().views.active.board.selection.insert(fp5_id);
    h.run();
    assert_eq!(guide_polygons(&h, true).len(), 1);
    let r5_labels = guide_labels(&h);
    assert_eq!(r5_labels.len(), 1);
    assert!(r5_labels[0].starts_with("Length OK"), "expected R5 Length OK, got {r5_labels:?}");
}
