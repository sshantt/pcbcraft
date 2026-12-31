//! F2 regression: cold live MCP `rules.explain` requests route through the deferred snapshot
//! worker queue (`CheckKind::RuleExplain` / `ExplainJob`), keeping graph/index/island builds off
//! the editor UI thread and matching synchronous headless `Session::execute`.
use super::*;
use craft_control::loopback::Connection;
use pcbcraft_engine::{
    ADD_FOOTPRINT, ADD_SYMBOL, INITIALIZE_BASELINE, NEW_PROJECT,
    board::{
        track::take_synchronous_contact_builds,
        update::take_terminal_net_index_builds,
    },
    design_rules,
    net_labels::take_named_graph_builds,
    nets::graph::{take_graph_builder_steps, take_sync_graph_builds},
    persistence::{decode_documents, encode_documents},
};

#[test]
fn cold_live_rules_explain_defers_off_ui_thread_and_matches_headless() {
    let mut app = PcbApp::default();
    let ctx = egui::Context::default();
    app.session.execute(NEW_PROJECT, &json!({"create_board": true})).unwrap();
    let edit = |session: &mut Session, command, mut params: Value| {
        params["expected_revision"] = json!(session.revision());
        session.execute(command, &params).unwrap_or_else(|error| panic!("{command}: {error}"))
    };
    let sym = edit(&mut app.session, ADD_SYMBOL, json!({"definition": "resistor", "at": {"x_nm": 0, "y_nm": 0}, "value": "10k"}));
    let component = sym["symbol"]["component"].as_u64().unwrap();
    let fp = edit(
        &mut app.session,
        ADD_FOOTPRINT,
        json!({"component": component, "definition": "0603", "at": {"x_nm": 10_000_000, "y_nm": 10_000_000}}),
    );
    let fp_id = fp["footprint"]["id"].as_str().unwrap().to_owned();
    edit(&mut app.session, INITIALIZE_BASELINE, json!({}));

    let board = app.session.project().unwrap().board_target().unwrap().board;
    edit(
        &mut app.session,
        design_rules::CREATE,
        json!({"definition": {"name": "Live Explain Clearance", "kind": "clearance_nm", "scope": {"boards": [board], "object_kinds": ["pad"]}, "value_nm": 280_000, "priority": 0, "enabled": {"live": true, "full": true}}}),
    );

    // Reopen as a genuinely cold snapshot with no UI selection.
    let docs = encode_documents(app.session.snapshot().unwrap()).unwrap();
    let cold = decode_documents(&docs).unwrap().with_cold_explain_caches();
    assert!(!cold.has_cached_named_graph());
    assert!(!cold.has_cached_board_net_authority());
    assert!(!cold.has_cached_authored_copper());
    app.session.open_snapshot(cold);
    app.live_control = Some(
        LiveControl::start_with_waits(&ctx, Waits { command: Duration::from_millis(100), deferred: Duration::from_secs(10) }).unwrap(),
    );

    #[cfg(feature = "performance-harness")]
    let _worker_lock = jobs::native_test_lock();
    #[cfg(feature = "performance-harness")]
    app.remote_check.queue.enable_native_worker();

    let pad_addr = format!("{fp_id}:1");
    let params = json!({"board": board, "object": pad_addr, "mode": "live"});
    let body = json!({
        "method": "engine.execute_versioned",
        "params": {
            "command": design_rules::EXPLAIN,
            "version": pcbcraft_engine::command_api::COMMAND_API_VERSION,
            "inspect": false,
            "params": params
        }
    });
    let endpoint = app.live_control.as_ref().unwrap();
    let mut client = Connection::connect(endpoint.port(), &endpoint.token, body, Duration::from_secs(10)).unwrap();

    // Reset all UI-thread work counters before admitting the cold live request.
    take_named_graph_builds();
    take_graph_builder_steps();
    take_sync_graph_builds();
    take_terminal_net_index_builds();
    take_synchronous_contact_builds();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_live_control(&ctx);
        assert_eq!(take_named_graph_builds(), 0, "F2: cold live explain must not build named_graph on UI thread");
        assert_eq!(take_graph_builder_steps(), 0, "F2: cold live explain must not step GraphBuilder on UI thread");
        assert_eq!(take_sync_graph_builds(), 0, "F2: cold live explain must not run Graph::build on UI thread");
        assert_eq!(take_terminal_net_index_builds(), 0, "F2: cold live explain must not build terminal_net_index on UI thread");
        assert_eq!(take_synchronous_contact_builds(), 0, "F2: cold live explain must not build copper islands on UI thread");
        if app.remote_check.request.is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "editor did not defer cold live rules.explain");
        thread::yield_now();
    }

    let finish_deadline = Instant::now() + Duration::from_secs(10);
    while app.remote_check.queue.busy() {
        app.native_project_tick(&ctx, Duration::ZERO);
        #[cfg(feature = "performance-harness")]
        {
            assert_eq!(take_named_graph_builds(), 0, "F2: native worker must keep named_graph off UI thread");
            assert_eq!(take_graph_builder_steps(), 0, "F2: native worker must keep GraphBuilder off UI thread");
            assert_eq!(take_sync_graph_builds(), 0, "F2: native worker must keep Graph::build off UI thread");
            assert_eq!(take_terminal_net_index_builds(), 0, "F2: native worker must keep terminal_net_index off UI thread");
            assert_eq!(take_synchronous_contact_builds(), 0, "F2: native worker must keep copper islands off UI thread");
        }
        assert!(Instant::now() < finish_deadline, "deferred rules.explain did not finish");
        thread::yield_now();
    }

    let reply = client.receive(pcbcraft_mcp::live::MAX_REPLY_BYTES).unwrap().unwrap();
    let expected = app.session.execute(design_rules::EXPLAIN, &params).unwrap();
    assert_eq!(reply["result"], expected, "live deferred rules.explain must match synchronous headless output: {reply}");
}