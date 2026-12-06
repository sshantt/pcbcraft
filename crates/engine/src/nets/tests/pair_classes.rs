use super::*;
use crate::net_classes::{
    self, PairDimensions, REMOVE_PAIR_CLASS, RESOLVE_PAIR_CLASS, SET_PAIR_CLASS,
    pair_classes::{PairResolutionContext, resolve_dimensions},
};

/// Layer-specific pair-class overrides beat the class default on that copper layer, round-trip
/// losslessly, and reject differently-cased duplicate copper-layer UUID keys without mutating state.
#[test]
fn pair_layer_override_wins() {
    let (mut s, pair) = fixture(true);
    apply(&mut s, crate::INITIALIZE_BOARD_SETUP, json!({"copper_layers":4}));
    let layers: Vec<_> = s.project().unwrap().board_setup().unwrap().copper_stack().map(|layer| layer.layer).collect();
    let class = Uuid::from_u128(1);
    apply(
        &mut s,
        SET_PAIR_CLASS,
        json!({"class":class,"name":"Lane","priority":1,"pairs":[pair],"gap_nm":150000,
        "layers":{(layers[2].to_string()):{"gap_nm":200000}}}),
    );
    for (layer, value, source) in [(layers[0], 150000, "class/default"), (layers[2], 200000, "class/layer")] {
        let result = resolve(&mut s, pair, json!({"layer":layer}));
        assert_eq!(result["gap_nm"]["value_nm"], value);
        assert_eq!(result["gap_nm"]["source"], source);
    }
    let docs = encode_documents(s.snapshot().unwrap()).unwrap();
    assert_eq!(encode_documents(decode_documents(&docs).unwrap()).unwrap(), docs);
    let rev = s.revision();
    let saved = encode_documents(s.snapshot().unwrap()).unwrap();
    let layer = Uuid::from_u128(0xabc);
    let mut duplicate_map = serde_json::Map::new();
    duplicate_map.insert(layer.to_string().to_lowercase(), json!({"gap_nm": 150000}));
    duplicate_map.insert(layer.to_string().to_uppercase(), json!({"gap_nm": 180000}));
    let duplicate_layers = json!({
        "class": Uuid::from_u128(2),
        "name": "Duplicate layers",
        "priority": 0,
        "pairs": [pair],
        "expected_revision": rev,
        "layers": Value::Object(duplicate_map)
    });
    let err = s.apply(SET_PAIR_CLASS, &duplicate_layers).unwrap_err();
    assert!(err.to_string().contains("distinct non-nil copper layer IDs"), "{err}");
    assert_eq!(s.revision(), rev);
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), saved);
}

/// Decode raw member names without letting a JSON value map normalize duplicate stored rows.
#[test]
fn stored_pair_class_layers_refuse_ambiguous_rows() {
    let (mut session, pair) = fixture(true);
    let layer = Uuid::from_u128(0xabc);
    apply(&mut session, SET_PAIR_CLASS, json!({"class":Uuid::from_u128(1),"name":"Lane","priority":0,"pairs":[pair]}));
    let mut docs = encode_documents(session.snapshot().unwrap()).unwrap();
    let mut entry: Value = serde_json::from_slice(&docs[ENTRY_POINT]).unwrap();
    entry["net_classes"]["pair_classes"][0]["layers"] = json!("ROWS");
    let template = entry.to_string();
    let rows = |count: u128| (1..=count).map(|i| format!(r#""{}":{{}}"#, Uuid::from_u128(i))).collect::<Vec<_>>().join(",");
    let encode = |members: &str| template.replace(r#""ROWS""#, &format!("{{{members}}}")).into_bytes();
    docs.insert(ENTRY_POINT.into(), encode(&rows(64)));
    assert_eq!(decode_documents(&docs).unwrap().net_classes().pair_classes[0].layers.len(), 64);
    for bad in [
        String::new(),
        format!(r#""{layer}":{{}},"{layer}":{{"width_nm":1}}"#),
        format!(r#""{layer}":{{}},"{}":{{}}"#, layer.to_string().to_uppercase()),
        format!(r#""{}":{{}}"#, layer.simple()),
        format!(r#""{}":{{}}"#, Uuid::nil()),
        format!(r#""{layer}":{{"gap_nm":null}}"#),
        format!(r#""{layer}":{{"gap_nm":1.0}}"#),
        rows(65),
    ] {
        docs.insert(ENTRY_POINT.into(), encode(&bad));
        assert!(decode_documents(&docs).is_err(), "accepted {bad}");
    }
    let class = entry["net_classes"]["pair_classes"][0].as_object_mut().unwrap();
    class.remove("layers");
    class.insert("gap_nm".into(), Value::Null);
    docs.insert(ENTRY_POINT.into(), serde_json::to_vec(&entry).unwrap());
    assert!(decode_documents(&docs).is_err());
}

/// A catalog-only change preserves a proven multi-sheet project's electrical inputs and never
/// enters full change preparation (the path that invalidates caches and reconciles both graphs).
#[test]
fn pair_class_edit_preserves_multisheet_connectivity() {
    let (mut session, pair) = fixture(true);
    apply(&mut session, crate::sheets::CREATE_SHEET, json!({"name":"Other"}));
    let sheet = session.project().unwrap().sheets().nth(1).unwrap().target;
    apply(&mut session, crate::net_labels::ADD, json!({"sheet":sheet.id(),"name":"CLK","style":"global","x_nm":0,"y_nm":0}));
    let class = Uuid::from_u128(1);
    let draft = |name| json!({"class":class,"name":name,"priority":0,"pairs":[pair]});
    apply(&mut session, SET_PAIR_CLASS, draft("First"));
    let before = session.snapshot().unwrap();
    assert!(before.layout.is_some() && before.has_sheet_occurrences() && before.requires_project_graph());
    encode_documents(before.clone()).unwrap();
    before.net_registry.require_records_proof(&before).unwrap();
    crate::pin_functions::FULL_PREPARATIONS.set(0);
    for (command, mut params) in [(SET_PAIR_CLASS, draft("Second")), (REMOVE_PAIR_CLASS, json!({"class":class}))] {
        params["expected_revision"] = json!(session.revision());
        params["dry_run"] = json!(true);
        session.execute(command, &params).unwrap();
        params["dry_run"] = json!(false);
        session.apply(command, &params).unwrap();
        let after = session.snapshot().unwrap();
        assert!(Arc::ptr_eq(&before.sheets, &after.sheets));
        assert!(Arc::ptr_eq(&before.named_graph, &after.named_graph));
        after.net_registry.require_records_proof(&after).unwrap();
    }
    assert_eq!(crate::pin_functions::FULL_PREPARATIONS.get(), 0);
}

/// Command dimensions follow JSON Schema's mathematical integers, while missing or technical
/// layer targets cannot acquire a rule. Both failures preserve the exact captured history.
#[test]
fn pair_layer_authoring_matches_query_integer_and_target_semantics() {
    use crate::CommandError;
    let (mut session, pair) = fixture(true);
    apply(&mut session, crate::INITIALIZE_BOARD_SETUP, json!({"copper_layers":4}));
    let setup = session.project().unwrap().board_setup().unwrap();
    let copper = setup.copper_stack().next().unwrap().layer;
    let technical = setup.layers().iter().find(|l| l.purpose != crate::board::setup::LayerPurpose::Copper).unwrap().id;
    let class = Uuid::from_u128(1);
    let draft = |layer: Uuid, gap: Value, rev: u64| json!({"class":class,"name":"Signal","priority":0,"pairs":[pair],"expected_revision":rev,"layers":{(layer.to_string()):{"gap_nm":gap}}});
    let mut valid = draft(copper, json!(1.0), session.revision());
    valid["priority"] = json!(3.0);
    valid["width_nm"] = json!(120000.0);
    valid["dry_run"] = json!(true);
    let preview = session.execute(SET_PAIR_CLASS, &valid).unwrap();
    assert_eq!(preview["pair_class_change"]["after"]["layers"][copper.to_string()]["gap_nm"].as_i64(), Some(1));
    valid["dry_run"] = json!(false);
    session.apply(SET_PAIR_CLASS, &valid).unwrap();
    let rules = resolve(&mut session, pair, json!({"layer":copper,"from_endpoint_nm":0.0}));
    assert_eq!(rules["gap_nm"]["value_nm"], 1);
    assert_eq!(rules["width_nm"]["value_nm"], 120000);
    assert_eq!(rules["classes"][0]["priority"], 3);
    assert_eq!(resolve(&mut session, pair, json!({"pair_override":{"gap_nm":2.0}}))["gap_nm"]["value_nm"], 2);
    let rev = session.revision();
    let source = session.snapshot().unwrap();
    let history = [session.undo.len(), session.redo.len()];
    for (layer, gap) in [(copper, json!(1.25)), (copper, Value::Null), (technical, json!(1)), (Uuid::from_u128(123), json!(1))] {
        let mut args = draft(layer, gap.clone(), rev);
        assert!(matches!(session.apply(SET_PAIR_CLASS, &args), Err(CommandError::InvalidParams(_))));
        args["dry_run"] = json!(true);
        assert!(matches!(session.execute(SET_PAIR_CLASS, &args), Err(CommandError::InvalidParams(_))));
        assert!(matches!(
            session.execute(RESOLVE_PAIR_CLASS, &json!({"pair":pair,"expected_revision":rev,"layer":layer,"pair_override":{"gap_nm":gap}})),
            Err(CommandError::InvalidParams(_))
        ));
    }
    assert!(Arc::ptr_eq(&source, &session.snapshot().unwrap()));
    assert_eq!(rev, session.revision());
    assert_eq!(history, [session.undo.len(), session.redo.len()]);

    // Retain historical IDs on read; renaming the class must not rewrite or rebind its row.
    let mut docs = encode_documents(source).unwrap();
    let gone = Uuid::from_u128(123);
    let mut entry: Value = serde_json::from_slice(&docs[ENTRY_POINT]).unwrap();
    entry["net_classes"]["pair_classes"][0]["layers"] = json!({(gone.to_string()):{"gap_nm":1}});
    docs.insert(ENTRY_POINT.into(), serde_json::to_vec(&entry).unwrap());
    session.open_snapshot(decode_documents(&docs).unwrap());
    let mut rename = draft(gone, json!(1), session.revision());
    rename["name"] = json!("Retained");
    session.apply(SET_PAIR_CLASS, &rename).unwrap();
    let retained = session.snapshot().unwrap();
    assert_eq!(retained.net_classes.pair_classes[0].layers[&gone].gap_nm, Some(1));
    assert!(session.apply(SET_PAIR_CLASS, &draft(gone, json!(2), session.revision())).is_err());
    assert!(Arc::ptr_eq(&retained, &session.snapshot().unwrap()));
}

/// The browser drives this same job with step(8). Cancel halfway through first adoption;
/// resubmission must match ordinary storage migration, including hierarchy and allocation metadata.
#[test]
fn legacy_pair_class_adoption_yields_before_document_sizing() {
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    let mut old = session.project().unwrap().clone();
    old.layout = None;
    old.circuit_use = None;
    old.numeric_id_high_water = None;
    for i in 1..64 {
        let child = old.new_sheet_record(Uuid::from_u128(i), format!("Child {i}")).unwrap();
        Arc::make_mut(&mut old.sheets).push(child);
    }
    let root = &mut Arc::make_mut(&mut old.sheets)[0];
    root.occurrence_id = None;
    Arc::make_mut(&mut root.subsheets).push(crate::hierarchy::SheetSymbol {
        id: 123,
        child: Uuid::from_u128(63),
        at: crate::Point { x_nm: 0, y_nm: 0 },
        size: None,
    });
    let expected = old.with_board_folders(".").unwrap().with_sheet_occurrences().unwrap();
    let mut session = Session::default();
    session.open_snapshot(Arc::new(old));
    let rev = session.revision();
    let source = session.snapshot().unwrap();
    let history = [session.undo.len(), session.redo.len()];
    let args = json!({"class":Uuid::from_u128(200),"name":"First","priority":0,"pairs":[],"expected_revision":rev});
    crate::pin_functions::FULL_PREPARATIONS.set(0);
    let mut job = session.prepare_pair_class_edit(SET_PAIR_CLASS, &args).unwrap();
    for _ in 0..10 {
        assert!(!job.step(8));
        assert!(job.document_work_done().is_none(), "the first browser batch drained legacy adoption");
    }
    drop(job);
    assert_eq!(session.revision(), rev);
    assert!(Arc::ptr_eq(&source, &session.snapshot().unwrap()));
    assert_eq!(history, [session.undo.len(), session.redo.len()]);
    session.apply(SET_PAIR_CLASS, &args).unwrap();
    let adopted = session.snapshot().unwrap();
    assert_eq!(adopted.sheet_instances(), expected.sheet_instances());
    assert_eq!(adopted.numeric_id_high_water, expected.numeric_id_high_water);
    assert_eq!(adopted.board_folder(), expected.board_folder());
    assert_eq!(crate::pin_functions::FULL_PREPARATIONS.get(), 0);
    let docs = encode_documents(adopted).unwrap();
    assert_eq!(encode_documents(decode_documents(&docs).unwrap()).unwrap(), docs);
}

/// Routine pair-class edits on an already-adopted 64-sheet project (with or without a net
/// registry) meter hierarchy validation in bounded slices without invoking synchronous
/// `install_sheet_instances`, cancel cleanly without mutating history, and persist equivalently.
#[test]
fn adopted_pair_class_second_edit_meters_hierarchy_without_reinstalling() {
    let class = Uuid::from_u128(200);

    // Case 1: 64-sheet project adopted from legacy (no net registry, phase 0 encoder path).
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    let mut old = session.project().unwrap().clone();
    old.layout = None;
    old.circuit_use = None;
    old.numeric_id_high_water = None;
    for i in 1..64 {
        let child = old.new_sheet_record(Uuid::from_u128(i), format!("Child {i}")).unwrap();
        Arc::make_mut(&mut old.sheets).push(child);
    }
    let root = &mut Arc::make_mut(&mut old.sheets)[0];
    root.occurrence_id = None;
    Arc::make_mut(&mut root.subsheets).push(crate::hierarchy::SheetSymbol {
        id: 123,
        child: Uuid::from_u128(63),
        at: crate::Point { x_nm: 0, y_nm: 0 },
        size: None,
    });
    let mut session = Session::default();
    session.open_snapshot(Arc::new(old));
    let first = json!({"class":class,"name":"First","priority":0,"pairs":[],"expected_revision":session.revision()});
    session.apply(SET_PAIR_CLASS, &first).unwrap();

    let adopted = session.snapshot().unwrap();
    assert!(adopted.has_sheet_occurrences());
    assert!(adopted.net_registry.records.is_empty());
    let rev = session.revision();
    let history = [session.undo.len(), session.redo.len()];
    let rename = json!({"class":class,"name":"Second","priority":0,"pairs":[],"expected_revision":rev});

    crate::pin_functions::FULL_PREPARATIONS.set(0);
    crate::instances::SHEET_INSTANCE_INSTALLS.set(0);
    let mut job = session.prepare_pair_class_edit(SET_PAIR_CLASS, &rename).unwrap();
    assert!(!job.step(8));
    assert_eq!(job.occurrence_work_done(), 0);
    assert!(job.document_work_done().is_none());
    let mut prev_occ = 0;
    for _ in 0..10 {
        assert!(!job.step(8));
        assert!(job.document_work_done().is_none(), "64-sheet adopted check drained in too few slices");
        let work = job.occurrence_work_done();
        assert!(work > prev_occ && work - prev_occ <= 8, "occurrence step exceeded budget: {prev_occ} -> {work}");
        prev_occ = work;
    }
    // Cancel mid-flight: revision, snapshot, and Undo/Redo history stay untouched.
    drop(job);
    assert_eq!(session.revision(), rev);
    assert!(Arc::ptr_eq(&adopted, &session.snapshot().unwrap()));
    assert_eq!(history, [session.undo.len(), session.redo.len()]);
    assert_eq!(crate::instances::SHEET_INSTANCE_INSTALLS.get(), 0);

    // Resubmit and drive to completion with the browser batch size of 8.
    let mut job = session.prepare_pair_class_edit(SET_PAIR_CLASS, &rename).unwrap();
    let mut occ_prev = 0;
    let mut doc_prev = 0;
    let mut slices = 0;
    while !job.step(8) {
        slices += 1;
        let occ = job.occurrence_work_done();
        assert!(occ - occ_prev <= 8, "occurrence budget exceeded: {occ_prev} -> {occ}");
        occ_prev = occ;
        if let Some(doc) = job.document_work_done() {
            assert!(doc - doc_prev <= 8, "document budget exceeded: {doc_prev} -> {doc}");
            doc_prev = doc;
        }
        assert!(slices < 5000, "second adopted pair-class edit did not converge");
    }
    assert!(job.occurrence_work_done() >= 128, "expected metered work across 64 sheets: {}", job.occurrence_work_done());
    assert!(doc_prev > 0, "expected native document sizing work");
    let prepared = job.take_result().unwrap().unwrap();
    assert!(prepared.is_effectful());
    session.complete_pair_class_edit(prepared, false).unwrap();
    let renamed = session.snapshot().unwrap();
    assert_eq!(crate::instances::SHEET_INSTANCE_INSTALLS.get(), 0);
    assert_eq!(crate::pin_functions::FULL_PREPARATIONS.get(), 0);
    assert_eq!(renamed.net_classes().pair_classes[0].name, "Second");
    assert!(Arc::ptr_eq(&adopted.sheets, &renamed.sheets));
    assert_eq!(renamed.sheet_instances(), adopted.sheet_instances());
    let docs = encode_documents(renamed.clone()).unwrap();
    let decoded = decode_documents(&docs).unwrap();
    assert_eq!(encode_documents(decoded.clone()).unwrap(), docs);
    assert_eq!(decoded.net_classes().pair_classes[0].name, "Second");

    // Case 2: 64-sheet adopted project WITH a net registry and pair (phase 36 -> 39 path).
    let (mut reg_session, pair) = fixture(true);
    for i in 1..64 {
        apply(&mut reg_session, crate::sheets::CREATE_SHEET, json!({"name":format!("Extra {i}")}));
    }
    apply(&mut reg_session, SET_PAIR_CLASS, json!({"class":class,"name":"RegFirst","priority":0,"pairs":[pair]}));
    let reg_before = reg_session.snapshot().unwrap();
    assert!(reg_before.has_sheet_occurrences() && !reg_before.net_registry.records.is_empty());
    let reg_rev = reg_session.revision();
    let reg_rename = json!({"class":class,"name":"RegSecond","priority":0,"pairs":[pair],"expected_revision":reg_rev});
    crate::pin_functions::FULL_PREPARATIONS.set(0);
    crate::instances::SHEET_INSTANCE_INSTALLS.set(0);
    let mut reg_job = reg_session.prepare_pair_class_edit(SET_PAIR_CLASS, &reg_rename).unwrap();
    let mut reg_occ = 0;
    while !reg_job.step(8) {
        let work = reg_job.occurrence_work_done();
        assert!(work - reg_occ <= 8, "registry occurrence budget exceeded: {reg_occ} -> {work}");
        reg_occ = work;
    }
    assert!(reg_job.occurrence_work_done() >= 128);
    let reg_prepared = reg_job.take_result().unwrap().unwrap();
    reg_session.complete_pair_class_edit(reg_prepared, false).unwrap();
    let reg_after = reg_session.snapshot().unwrap();
    assert_eq!(crate::instances::SHEET_INSTANCE_INSTALLS.get(), 0);
    assert_eq!(crate::pin_functions::FULL_PREPARATIONS.get(), 0);
    assert!(Arc::ptr_eq(&reg_before.sheets, &reg_after.sheets));
    assert_eq!(reg_after.net_classes().pair_classes[0].name, "RegSecond");
    let reg_docs = encode_documents(reg_after).unwrap();
    assert_eq!(encode_documents(decode_documents(&reg_docs).unwrap()).unwrap(), reg_docs);
}

/// Neck gap and width apply up to the inclusive endpoint distance limit and fall back outside it.
#[test]
fn pair_neck_gap_resolved() {
    let (mut s, pair) = fixture(false);
    apply(
        &mut s,
        SET_PAIR_CLASS,
        json!({"class":Uuid::from_u128(1),"name":"Lane","priority":0,"pairs":[pair],
        "gap_nm":150000,"neck_gap_nm":100000,"width_nm":180000,"neck_width_nm":120000,"neck_max_length_nm":300000}),
    );
    let inside = resolve(&mut s, pair, json!({"from_endpoint_nm":300000}));
    assert_eq!(inside["effective_gap_nm"]["value_nm"], 100000);
    assert_eq!(inside["effective_width_nm"]["value_nm"], 120000);
    let outside = resolve(&mut s, pair, json!({"from_endpoint_nm":300001}));
    assert_eq!(outside["effective_gap_nm"]["value_nm"], 150000);
    assert_eq!(outside["effective_width_nm"]["value_nm"], 180000);
}

/// Neck gap or width exceeding the ordinary dimension is refused without advancing revision,
/// while neck dimensions equal to the ordinary values are accepted.
#[test]
fn pair_neck_gap_above_gap_refused() {
    let (mut s, pair) = fixture(false);
    let rev = s.revision();
    for (neck_gap, neck_width) in [(150001, 180000), (150000, 180001)] {
        let params = json!({"class":Uuid::from_u128(1),"name":"Lane","priority":0,"pairs":[pair],"gap_nm":150000,
            "width_nm":180000,"neck_gap_nm":neck_gap,"neck_width_nm":neck_width,"expected_revision":rev});
        assert!(s.apply(SET_PAIR_CLASS, &params).unwrap_err().to_string().contains("cannot exceed"));
        assert_eq!(s.revision(), rev);
    }
    apply(
        &mut s,
        SET_PAIR_CLASS,
        json!({"class":Uuid::from_u128(1),"name":"Lane","priority":0,"pairs":[pair],
        "gap_nm":150000,"width_nm":180000,"neck_gap_nm":150000,"neck_width_nm":180000}),
    );
}

/// Region overrides take precedence over class defaults while preserving lower-precedence opinions.
#[test]
fn pair_region_beats_class() {
    let (mut s, pair) = fixture(false);
    apply(&mut s, SET_PAIR_CLASS, json!({"class":Uuid::from_u128(1),"name":"Lane","priority":0,"pairs":[pair],"gap_nm":150000}));
    let catalog = s.project().unwrap().net_classes();
    let ctx = PairResolutionContext { region: Some(PairDimensions { gap_nm: Some(120000), ..Default::default() }), ..Default::default() };
    let inside = resolve_dimensions(&[&catalog.pair_classes[0]], catalog, &ctx);
    assert_eq!(inside["gap_nm"]["value_nm"], 120000);
    assert_eq!(inside["gap_nm"]["source"], "region");
    assert_eq!(inside["gap_nm"]["opinions"][1]["value_nm"], 150000);
    assert_eq!(resolve(&mut s, pair, json!({}))["gap_nm"]["source"], "class/default");
}

/// Equal-priority disagreement picks the stricter dimension and reports conflict, while higher
/// priority wins without conflict for both layer-aware dimensions and class-level skew limits.
#[test]
fn pair_equal_priority_conflict_stricter() {
    let (mut s, pair) = fixture(false);
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    apply(&mut s, SET_PAIR_CLASS, json!({"class":first,"name":"First","priority":1,"pairs":[pair],"gap_nm":150000}));
    apply(&mut s, SET_PAIR_CLASS, json!({"class":second,"name":"Second","priority":1,"pairs":[pair],"gap_nm":180000}));
    let result = resolve(&mut s, pair, json!({}));
    assert_eq!(result["gap_nm"]["value_nm"], 180000);
    assert_eq!(result["gap_nm"]["conflict"], true);
    assert_eq!(result["gap_nm"]["opinions"].as_array().unwrap().len(), 2);
    apply(&mut s, SET_PAIR_CLASS, json!({"class":first,"name":"First","priority":2,"pairs":[pair],"gap_nm":150000,"max_skew_nm":500}));
    apply(&mut s, SET_PAIR_CLASS, json!({"class":second,"name":"Second","priority":1,"pairs":[pair],"gap_nm":180000,"max_skew_nm":300}));
    let result = resolve(&mut s, pair, json!({}));
    assert_eq!(result["gap_nm"]["value_nm"], 150000);
    assert_eq!(result["gap_nm"]["conflict"], false);
    assert_eq!(result["max_skew_nm"]["value_nm"], 500);
    assert_eq!(result["max_skew_nm"]["winner"], json!(first));
    assert_eq!(result["max_skew_nm"]["conflict"], false);
}

/// Comparing an earlier `result_revision` against the current project marks cached resolutions
/// stale after a pair-class rule edit and returns the updated value.
#[test]
fn pair_result_stale_after_rule_edit() {
    let (mut s, pair) = fixture(false);
    let class = Uuid::from_u128(1);
    apply(&mut s, SET_PAIR_CLASS, json!({"class":class,"name":"Lane","priority":0,"pairs":[pair],"gap_nm":150000}));
    let before = resolve(&mut s, pair, json!({}));
    let result_revision = &before["rule_revision"];
    assert_eq!(resolve(&mut s, pair, json!({"result_revision":result_revision}))["stale"], false);
    apply(&mut s, SET_PAIR_CLASS, json!({"class":class,"name":"Lane","priority":0,"pairs":[pair],"gap_nm":180000}));
    let after = resolve(&mut s, pair, json!({"result_revision":result_revision}));
    assert_eq!(after["stale"], true);
    assert_eq!(after["gap_nm"]["value_nm"], 180000);
}

/// Query the engine without mutation; the expected project revision stays separate from any cached result revision.
fn resolve(s: &mut Session, pair: Uuid, mut params: Value) -> Value {
    params["pair"] = json!(pair);
    params["expected_revision"] = json!(s.revision());
    s.execute(RESOLVE_PAIR_CLASS, &params).unwrap()["pair_class_resolution"].clone()
}

/// Author both polarities by commands, on the same schematic/board instance home as the pair.
fn fixture(board: bool) -> (Session, Uuid) {
    let (mut session, pins) = circuit(4, board);
    connect(&mut session, &pins[0], &pins[1]);
    connect(&mut session, &pins[2], &pins[3]);
    let positive = promote(&mut session, &pins[0]);
    let negative = promote(&mut session, &pins[2]);
    let pair = new_pair_id().unwrap();
    apply(&mut session, CREATE_PAIR, json!({"pair":pair,"name":"Signal","positive":positive,"negative":negative}));
    (session, pair)
}

/// Conflicting gaps at equal priority keep provenance and select the stricter value. Deletion
/// and Undo preserve the relationship; native round trips preserve both instance homes.
#[test]
fn pair_classes_resolve_conflicting_gaps_without_replacing_pairs() {
    for board in [false, true] {
        let (mut session, pair) = fixture(board);
        apply(&mut session, net_classes::CREATE, json!({"name":"Signals","rules":{"clearance_nm":120000}}));
        let net_class = session.project().unwrap().net_classes().definitions[0].id;
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let base = encode_documents(session.snapshot().unwrap()).unwrap();
        let before = session.project().unwrap().differential_pairs()[0].clone();
        let params = json!({"class":a,"name":"Wide","priority":1,"net_class":net_class,"gap_nm":250000,"max_skew_nm":400,"pairs":[pair]});
        apply(&mut session, SET_PAIR_CLASS, params.clone());
        apply(&mut session, SET_PAIR_CLASS, json!({"class":b,"name":"Tight","priority":1,"gap_nm":180000,"max_skew_nm":300,"pairs":[pair]}));
        let report = session.execute(RESOLVE_PAIR_CLASS, &json!({"pair":pair,"expected_revision":session.revision()})).unwrap();
        let report = &report["pair_class_resolution"];
        assert_eq!(report["gap_nm"]["winner"], json!(a));
        assert_eq!(report["gap_nm"]["value_nm"], 250000);
        assert_eq!(report["gap_nm"]["conflict"], true);
        assert_eq!(report["max_skew_nm"]["winner"], json!(b));
        assert_eq!(report["classes"][0]["net_class"], json!(net_class));
        assert_eq!(report["gap_nm"]["opinions"][1]["class"], json!(b));

        let saved = encode_documents(session.snapshot().unwrap()).unwrap();
        let entry: Value = serde_json::from_slice(&saved[ENTRY_POINT]).unwrap();
        assert_eq!(entry["format"], "pcbcraft-project/70");
        assert_eq!(entry["net_classes"]["format"], "pcbcraft-net-classes/5");
        assert_eq!(encode_documents(decode_documents(&saved).unwrap()).unwrap(), saved);
        let mut malformed = saved.clone();
        let mut bad = entry.clone();
        bad["net_classes"]["pair_classes"][0]["pairs"][0] = json!(Uuid::from_u128(100));
        malformed.insert(ENTRY_POINT.into(), serde_json::to_vec(&bad).unwrap());
        assert!(decode_documents(&malformed).unwrap_err().contains("unknown differential pair"));
        bad = entry;
        bad["format"] = json!("pcbcraft-project/68");
        malformed.insert(ENTRY_POINT.into(), serde_json::to_vec(&bad).unwrap());
        assert!(decode_documents(&malformed).unwrap_err().contains("pcbcraft-project/70 and a nonempty pair-class catalog require each other."));

        let revision = session.revision();
        let mut preview = params;
        preview["expected_revision"] = json!(revision);
        preview["dry_run"] = json!(true);
        assert_eq!(session.execute(SET_PAIR_CLASS, &preview).unwrap()["pair_class_change"]["changed"], false);
        assert_eq!(session.revision(), revision);
        let refused = session.apply(net_classes::REMOVE, &json!({"class":net_class,"expected_revision":revision})).unwrap_err();
        assert!(refused.to_string().contains("pair-class references"));
        assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), saved);
        apply(&mut session, REMOVE_PAIR_CLASS, json!({"class":a}));
        assert_eq!(session.project().unwrap().differential_pairs()[0], before);
        apply(&mut session, "edit.undo", json!({}));
        assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), saved);
        apply(&mut session, REMOVE_PAIR_CLASS, json!({"class":a}));
        apply(&mut session, REMOVE_PAIR_CLASS, json!({"class":b}));
        assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), base);
    }
}

/// A pair class beside an active designator lock selects project/70 in both instance homes.
/// Reopening keeps both records, retired draft headers are refused, and clearing the lock keeps /70.
#[test]
fn pair_classes_and_designator_locks_round_trip_together() {
    for board in [false, true] {
        let (mut session, pair) = fixture(board);
        let symbol = session.project().unwrap().symbols()[0].id();
        apply(&mut session, SET_PAIR_CLASS, json!({"class":Uuid::from_u128(1),"name":"Wide","priority":1,"pairs":[pair]}));
        let fields = json!({"symbol":symbol,"reference":"R9","value":"R"});
        let mut locked_fields = fields.clone();
        locked_fields["designator_locked"] = json!(true);
        apply(&mut session, crate::SET_SYMBOL_FIELDS, locked_fields);
        let both = encode_documents(session.snapshot().unwrap()).unwrap();
        let entry: Value = serde_json::from_slice(&both[ENTRY_POINT]).unwrap();
        assert_eq!(entry["format"], "pcbcraft-project/70");
        assert_eq!(entry["net_classes"]["pair_classes"][0]["pairs"][0], json!(pair));
        let reopened = decode_documents(&both).unwrap();
        assert_eq!(reopened.net_classes.pair_classes.len(), 1);
        assert!(reopened.components.values().any(|part| part.designator_locked));
        assert_eq!(encode_documents(reopened.clone()).unwrap(), both);
        for format in ["pcbcraft-project/50", "pcbcraft-project/58", "pcbcraft-project/68"] {
            let mut bad = entry.clone();
            bad["format"] = json!(format);
            let mut malformed = both.clone();
            malformed.insert(ENTRY_POINT.into(), serde_json::to_vec(&bad).unwrap());
            let error = decode_documents(&malformed).unwrap_err();
            if format == "pcbcraft-project/68" {
                assert!(error.contains("pcbcraft-project/70 and a nonempty pair-class catalog require each other."), "{error}");
            }
        }
        session.open_snapshot(reopened);
        let mut unlocked_fields = fields;
        unlocked_fields["designator_locked"] = json!(false);
        apply(&mut session, crate::SET_SYMBOL_FIELDS, unlocked_fields);
        let classes_only = encode_documents(session.snapshot().unwrap()).unwrap();
        let entry: Value = serde_json::from_slice(&classes_only[ENTRY_POINT]).unwrap();
        assert_eq!(entry["format"], "pcbcraft-project/70");
        assert!(entry["components"].as_array().unwrap().iter().all(|part| part.get("designator_locked").is_none()));
        assert_eq!(encode_documents(decode_documents(&classes_only).unwrap()).unwrap(), classes_only);
        assert_eq!(entry["net_classes"]["pair_classes"][0]["pairs"][0], json!(pair));
    }
}

/// Actual schematic copy serializes and reopens without project-owned pairs/classes, whether
/// or not an ordinary net-class catalog remains in the fragment.
#[test]
fn schematic_copy_omits_pair_classes_and_keeps_ordinary_net_classes() {
    for ordinary_class in [false, true] {
        let (mut session, pair) = fixture(false);
        if ordinary_class {
            apply(&mut session, net_classes::CREATE, json!({"name":"Signals","rules":{}}));
        }
        let reference = session.project().unwrap().net_classes().definitions.first().map(|class| class.id);
        let mut params = json!({"class":Uuid::from_u128(1),"name":"Pair rules","priority":0,"pairs":[pair]});
        if let Some(id) = reference {
            params["net_class"] = json!(id);
        }
        apply(&mut session, SET_PAIR_CLASS, params);
        let project = session.snapshot().unwrap();
        let before = encode_documents(project.clone()).unwrap();
        let revision = session.revision();
        let copied = session
            .execute(
                crate::clipboard::COPY,
                &json!({
                    "items":Selection::one_symbol(project.symbols()[0].id()),"expected_revision":revision
                }),
            )
            .unwrap();
        let text = copied["clipboard"].as_str().unwrap();
        assert_eq!(crate::clipboard::Fragment::from_text(text).unwrap().counts(), (1, 0, 0));
        let envelope: Value = serde_json::from_str(text).unwrap();
        let entry: Value = serde_json::from_str(envelope["documents"][ENTRY_POINT].as_str().unwrap()).unwrap();
        let catalog = &entry["net_classes"];
        assert!(catalog.get("pair_classes").is_none());
        if let Some(id) = reference {
            assert_eq!(catalog["format"], net_classes::FORMAT);
            assert_eq!(catalog["definitions"][0]["id"], json!(id));
        } else {
            assert!(entry.get("net_classes").is_none());
        }
        assert_eq!(session.revision(), revision);
        assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
    }
}

/// Removal previews report all and only the containing classes, without changing bytes.
/// Apply retains the classes and nets; Undo restores the exact pre-removal project.
#[test]
fn pair_removal_prunes_memberships_without_removing_class() {
    for bound in [false, true] {
        let (mut session, pair) = fixture(true);
        let [a, b, c] = [1, 2, 3].map(Uuid::from_u128);
        // Insert in noncanonical order to check preview stability and exclusion of unrelated classes.
        for (class, name, member) in [(c, "Fast", bound), (b, "Unrelated", false), (a, "Slow", bound)] {
            let pairs: Vec<_> = member.then_some(pair).into_iter().collect();
            apply(&mut session, SET_PAIR_CLASS, json!({"class":class,"name":name,"priority":0,"pairs":pairs}));
        }
        let snapshot = session.snapshot().unwrap();
        let before = encode_documents(snapshot.clone()).unwrap();
        let revision = session.revision();
        let params = json!({"pair":pair,"expected_revision":revision});
        let mut dry_run = params.clone();
        dry_run["dry_run"] = json!(true);
        let result = session.execute(REMOVE_PAIR, &dry_run).unwrap();
        let change = &result["pair_change"];
        assert_eq!(result["revision"], revision);
        assert_eq!(change["changed"], true);
        assert_eq!(change["before"]["id"], json!(pair));
        assert_eq!(change["after"], Value::Null);
        let affected = if bound { vec![a, c] } else { vec![] };
        assert_eq!(change["affected_pair_classes"], json!(affected));
        assert_eq!(session.revision(), revision);
        assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);

        session.apply(REMOVE_PAIR, &params).unwrap();
        assert_eq!(session.revision(), revision + 1);
        let removed = session.snapshot().unwrap();
        // Ordinary Save can revalidate records; check the published candidate before Save.
        removed.net_registry.require_records_proof(&removed).unwrap();
        let after = encode_documents(removed).unwrap();
        let reopened = decode_documents(&after).unwrap();
        assert!(reopened.differential_pairs().is_empty());
        assert_eq!(reopened.net_registry.records, snapshot.net_registry.records);
        let actual = &reopened.net_classes().pair_classes;
        let mut expected = snapshot.net_classes().pair_classes.clone();
        for class in &mut expected {
            if affected.contains(&class.id) {
                class.pairs.clear();
            }
        }
        assert_eq!(actual, &expected);
        assert_eq!(encode_documents(reopened).unwrap(), after);
        apply(&mut session, "edit.undo", json!({}));
        assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
    }
}

/// Resolving pair classes is a query: a read-only session returns the same resolution as an
/// editing session through execute and apply, while pair-class edits stay out of scope and the
/// snapshot keeps its bytes.
#[test]
fn read_only_session_resolves_pair_classes_without_editing() {
    let (mut session, pair) = fixture(true);
    let class = Uuid::from_u128(1);
    apply(&mut session, SET_PAIR_CLASS, json!({"class":class,"name":"Wide","priority":1,"gap_nm":250000,"pairs":[pair]}));
    let expected = session.execute(RESOLVE_PAIR_CLASS, &json!({"pair":pair,"expected_revision":session.revision()})).unwrap();
    let snapshot = session.snapshot().unwrap();
    let saved = encode_documents(snapshot.clone()).unwrap();
    let mut reader = Session::with_scope(crate::SessionScope::ReadOnly);
    reader.open_snapshot(snapshot);
    let revision = reader.revision();
    let params = json!({"pair":pair,"expected_revision":revision});
    let actual = reader.execute(RESOLVE_PAIR_CLASS, &params).unwrap();
    let mut expected_resolution = expected["pair_class_resolution"].clone();
    assert_eq!(expected_resolution["rule_revision"], session.revision());
    expected_resolution["rule_revision"] = json!(revision);
    assert_eq!(actual["pair_class_resolution"], expected_resolution);
    assert_eq!(actual["pair_class_resolution"]["gap_nm"]["value_nm"], 250000);
    assert_eq!(reader.apply(RESOLVE_PAIR_CLASS, &params).unwrap(), revision);
    let refused_set =
        reader.apply(SET_PAIR_CLASS, &json!({"class":class,"name":"Blocked","priority":1,"pairs":[pair],"expected_revision":revision})).unwrap_err();
    assert_eq!(refused_set.code(), crate::error_codes::ErrorCode::OutOfScope);
    let refused = reader.apply(REMOVE_PAIR_CLASS, &json!({"class":class,"expected_revision":revision})).unwrap_err();
    assert_eq!(refused.code(), crate::error_codes::ErrorCode::OutOfScope);
    assert_eq!(reader.revision(), revision);
    assert_eq!(encode_documents(reader.snapshot().unwrap()).unwrap(), saved);
}

/// Pair-class preview and apply both enforce the 16 MiB native project-document byte limit
/// through the shared incremental `PairClassEditJob`, leaving snapshot, revision, Undo/Redo
/// stacks, and encoded bytes untouched on refusal.
#[test]
fn pair_class_preview_and_apply_refuse_native_project_overflow() {
    use crate::{CommandError, persistence::MAX_DOCUMENT_BYTES, schematic::fields::Field};

    let (mut session, pins) = circuit(36, false);
    connect(&mut session, &pins[0], &pins[1]);
    connect(&mut session, &pins[2], &pins[3]);
    let p = promote(&mut session, &pins[0]);
    let n = promote(&mut session, &pins[2]);
    let pair = new_pair_id().unwrap();
    apply(&mut session, CREATE_PAIR, json!({"pair":pair,"name":"Signal","positive":p,"negative":n}));
    let class = Uuid::from_u128(1);
    let edit = |name: &str| json!({"class":class,"name":name,"priority":1,"pairs":[pair]});
    apply(&mut session, SET_PAIR_CLASS, edit("A"));

    let mut project = session.project().unwrap().clone();
    for component in Arc::make_mut(&mut project.components).values_mut() {
        component.metadata.fields =
            (1..=64).map(|i| (Uuid::from_u128(i).to_string(), Field { name: format!("Test field {i}"), value: String::new() })).collect();
    }
    let base = encode_documents(Arc::new(project.clone())).unwrap();
    let mut padding = MAX_DOCUMENT_BYTES - base[ENTRY_POINT].len() - 32;
    for component in Arc::make_mut(&mut project.components).values_mut() {
        for field in component.metadata.fields.values_mut() {
            let chunk = padding.min(2048 * 4);
            field.value = "😀".repeat(chunk / 4);
            field.value.push_str(["", "x", "λ", "界"][chunk % 4]);
            padding -= chunk;
        }
        component.metadata.validate().unwrap();
    }
    assert_eq!(padding, 0);
    let docs = encode_documents(Arc::new(project)).unwrap();
    assert_eq!(MAX_DOCUMENT_BYTES - docs[ENTRY_POINT].len(), 32);
    session.open_snapshot(decode_documents(&docs).unwrap());

    apply(&mut session, SET_PAIR_CLASS, edit("AB"));
    apply(&mut session, SET_PAIR_CLASS, edit("ABC"));
    apply(&mut session, "edit.undo", json!({}));
    let snapshot = session.snapshot().unwrap();
    let saved = encode_documents(snapshot.clone()).unwrap();
    let revision = session.revision();
    let [undo, redo] = [session.undo.len(), session.redo.len()];
    assert!(undo > 0 && redo > 0);

    let mut small = edit("ABCD");
    small["expected_revision"] = json!(revision);
    small["dry_run"] = json!(true);
    assert_eq!(session.execute(SET_PAIR_CLASS, &small).unwrap()["pair_class_change"]["changed"], true);

    let mut large = edit(&"😀".repeat(200));
    large["expected_revision"] = json!(revision);
    let error = session.apply(SET_PAIR_CLASS, &large).unwrap_err();
    assert!(matches!(&error, CommandError::CapExceeded(message) if message.contains("size limit")), "{error:?}");
    large["dry_run"] = json!(true);
    assert_eq!(session.execute(SET_PAIR_CLASS, &large).unwrap_err(), error);
    assert_eq!(session.revision(), revision);
    assert!(Arc::ptr_eq(&session.snapshot().unwrap(), &snapshot));
    assert_eq!([session.undo.len(), session.redo.len()], [undo, redo]);
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), saved);

    // An incremental job prepared at this revision steps across bounded batches and is refused
    // as stale once redo advances the session.
    let mut prepared_params = edit("ABD");
    prepared_params["expected_revision"] = json!(revision);
    let mut job = session.prepare_pair_class_edit(SET_PAIR_CLASS, &prepared_params).unwrap();
    assert!(job.document_work_done().is_none());
    assert!(!job.step(1));
    for _ in 0..8 {
        if job.document_work_done().is_some() {
            break;
        }
        assert!(!job.step(1));
    }
    assert!(job.occurrence_work_done() > 0);
    assert!(job.document_work_done().is_some());
    while !job.step(64) {}
    let prepared = job.take_result().unwrap().unwrap();
    assert!(prepared.is_effectful());

    apply(&mut session, "edit.redo", json!({}));
    assert_eq!(session.project().unwrap().net_classes().pair_classes[0].name, "ABC");
    assert!(matches!(session.complete_pair_class_edit(prepared, false), Err(CommandError::StaleRevision { .. })));
    assert!(encode_documents(session.snapshot().unwrap()).is_ok());
}

/// Published pair-class schemas and runtime validation agree on name trimming/length/controls,
/// non-nil hyphenated UUIDs, and lowercase-canonical unique keys in `pairs` and `layers`.
#[test]
fn pair_class_command_schemas_match_runtime_validation() {
    let described: Vec<Value> = crate::catalog().iter().map(crate::Command::to_json).collect();
    let schema_of = |id: &str| described.iter().find(|entry| entry["id"] == id).unwrap()["params"]["properties"].clone();
    let set_props = schema_of(SET_PAIR_CLASS);
    let remove_props = schema_of(REMOVE_PAIR_CLASS);
    let resolve_props = schema_of(RESOLVE_PAIR_CLASS);

    let nil = Uuid::nil().to_string();
    for field in [&set_props["class"], &set_props["net_class"], &remove_props["class"], &resolve_props["pair"], &resolve_props["layer"]] {
        assert_eq!(field["minLength"], 36);
        assert_eq!(field["maxLength"], 36);
        assert_eq!(field["not"]["const"], nil);
        assert_eq!(field["pattern"], "^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$");
    }
    assert_eq!(set_props["name"]["minLength"], 1);
    assert_eq!(set_props["name"]["maxLength"], 200);
    assert!(set_props["name"]["not"]["pattern"].is_string());
    for canonical in [&set_props["pairs"]["items"], &set_props["layers"]["propertyNames"]] {
        assert_eq!(canonical["minLength"], 36);
        assert_eq!(canonical["maxLength"], 36);
        assert_eq!(canonical["not"]["const"], nil);
        assert_eq!(canonical["pattern"], "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$");
    }

    let (mut session, pair) = fixture(false);
    let rev = session.revision();
    let snapshot = session.snapshot().unwrap();
    let class = Uuid::from_u128(1);
    let layer = Uuid::from_u128(0xabc);
    for row in [&set_props["layers"]["additionalProperties"], &resolve_props["pair_override"]] {
        assert_eq!(row["properties"]["gap_nm"]["type"], "integer");
    }
    let history = [session.undo.len(), session.redo.len()];
    let invalid_set_cases = vec![
        json!({"class":class,"name":"Lane","priority":0,"pairs":[pair],"layers":{(layer.to_string()):{"gap_nm":null}}}),
        json!({"class":class,"name":"","priority":0,"pairs":[pair]}),
        json!({"class":class,"name":" Leading","priority":0,"pairs":[pair]}),
        json!({"class":class,"name":"Trailing ","priority":0,"pairs":[pair]}),
        json!({"class":class,"name":"Tab\tName","priority":0,"pairs":[pair]}),
        json!({"class":class,"name":"x".repeat(201),"priority":0,"pairs":[pair]}),
        json!({"class":Uuid::nil(),"name":"Lane","priority":0,"pairs":[pair]}),
        json!({"class":class.simple().to_string(),"name":"Lane","priority":0,"pairs":[pair]}),
        json!({"class":class,"name":"Lane","priority":0,"net_class":Uuid::nil(),"pairs":[pair]}),
        json!({"class":class,"name":"Lane","priority":0,"pairs":[Uuid::nil()]}),
        json!({"class":class,"name":"Lane","priority":0,"pairs":[pair.simple().to_string()]}),
        json!({"class":class,"name":"Lane","priority":0,"pairs":[pair.to_string().to_uppercase()]}),
        json!({"class":class,"name":"Lane","priority":0,"pairs":[pair.to_string(), pair.to_string().to_uppercase()]}),
        json!({"class":class,"name":"Lane","priority":0,"pairs":[pair],"layers":{(Uuid::nil().to_string()):{"gap_nm":150000}}}),
        json!({"class":class,"name":"Lane","priority":0,"pairs":[pair],"layers":{(layer.simple().to_string()):{"gap_nm":150000}}}),
        json!({"class":class,"name":"Lane","priority":0,"pairs":[pair],"layers":{(layer.to_string().to_uppercase()):{"gap_nm":150000}}}),
    ];
    for mut params in invalid_set_cases {
        params["expected_revision"] = json!(rev);
        let apply_err = session.apply(SET_PAIR_CLASS, &params).unwrap_err();
        assert!(matches!(apply_err, crate::CommandError::InvalidParams(_)), "apply {params}: {apply_err:?}");
        params["dry_run"] = json!(true);
        let preview_err = session.execute(SET_PAIR_CLASS, &params).unwrap_err();
        assert!(matches!(preview_err, crate::CommandError::InvalidParams(_)), "preview {params}: {preview_err:?}");
    }
    for mut params in [json!({"class":Uuid::nil()}), json!({"class":class.simple().to_string()})] {
        params["expected_revision"] = json!(rev);
        let apply_err = session.apply(REMOVE_PAIR_CLASS, &params).unwrap_err();
        assert!(matches!(apply_err, crate::CommandError::InvalidParams(_)), "apply remove {params}: {apply_err:?}");
        params["dry_run"] = json!(true);
        let preview_err = session.execute(REMOVE_PAIR_CLASS, &params).unwrap_err();
        assert!(matches!(preview_err, crate::CommandError::InvalidParams(_)), "preview remove {params}: {preview_err:?}");
    }
    for mut params in [
        json!({"pair":pair,"pair_override":{"gap_nm":null}}),
        json!({"pair":Uuid::nil()}),
        json!({"pair":pair.simple().to_string()}),
        json!({"pair":pair,"layer":Uuid::nil()}),
        json!({"pair":pair,"layer":layer.simple().to_string()}),
    ] {
        params["expected_revision"] = json!(rev);
        let err = session.execute(RESOLVE_PAIR_CLASS, &params).unwrap_err();
        assert!(matches!(err, crate::CommandError::InvalidParams(_)), "resolve {params}: {err:?}");
    }
    assert_eq!(session.revision(), rev);
    assert!(Arc::ptr_eq(&session.snapshot().unwrap(), &snapshot));
    assert_eq!([session.undo.len(), session.redo.len()], history);
}

/// Published pair-class schemas and runtime command admission agree on the unsigned 64-bit
/// revision ceiling (`u64::MAX`), reject `2^64`, and enforce the integer-token convention on
/// `expected_revision` (set/remove/resolve) and `result_revision` (resolve) without mutating state.
#[test]
fn pair_class_revision_bounds_match_schema_and_admission() {
    use crate::CommandError;

    let described: Vec<Value> = crate::catalog().iter().map(crate::Command::to_json).collect();
    let published: Value = serde_json::from_str(include_str!("../../../../../docs/schemas/command-contracts.json")).unwrap();
    for (command, field) in [
        (SET_PAIR_CLASS, "expected_revision"),
        (REMOVE_PAIR_CLASS, "expected_revision"),
        (RESOLVE_PAIR_CLASS, "expected_revision"),
        (RESOLVE_PAIR_CLASS, "result_revision"),
    ] {
        let live = &described.iter().find(|entry| entry["id"] == command).unwrap()["params"]["properties"][field];
        let snap = &published["commands"][command]["params"]["properties"][field];
        for schema in [live, snap] {
            assert_eq!(schema["type"], "integer", "{command}.{field}");
            assert_eq!(schema["minimum"], json!(0), "{command}.{field}");
            assert_eq!(schema["maximum"], json!(u64::MAX), "{command}.{field}");
        }
    }

    let (mut session, pair) = fixture(false);
    let class = Uuid::from_u128(1);
    apply(&mut session, SET_PAIR_CLASS, json!({"class":class,"name":"Lane","priority":0,"pairs":[pair]}));
    let rev = session.revision();
    let snapshot = session.snapshot().unwrap();
    let history = [session.undo.len(), session.redo.len()];

    // Boundary u64::MAX passes schema/admission: expected_revision triggers StaleRevision, and
    // result_revision succeeds with stale: true.
    let max_u64 = serde_json::from_str::<Value>("18446744073709551615").unwrap();
    let stale_set = json!({"class":class,"name":"Next","priority":0,"pairs":[pair],"expected_revision":max_u64});
    let stale_set_dry = json!({"class":class,"name":"Next","priority":0,"pairs":[pair],"expected_revision":max_u64,"dry_run":true});
    let stale_remove = json!({"class":class,"expected_revision":max_u64});
    let stale_remove_dry = json!({"class":class,"expected_revision":max_u64,"dry_run":true});
    let stale_resolve = json!({"pair":pair,"expected_revision":max_u64});
    assert_eq!(session.apply(SET_PAIR_CLASS, &stale_set).unwrap_err(), CommandError::StaleRevision { current: rev });
    assert_eq!(session.execute(SET_PAIR_CLASS, &stale_set_dry).unwrap_err(), CommandError::StaleRevision { current: rev });
    assert_eq!(session.apply(REMOVE_PAIR_CLASS, &stale_remove).unwrap_err(), CommandError::StaleRevision { current: rev });
    assert_eq!(session.execute(REMOVE_PAIR_CLASS, &stale_remove_dry).unwrap_err(), CommandError::StaleRevision { current: rev });
    assert_eq!(session.execute(RESOLVE_PAIR_CLASS, &stale_resolve).unwrap_err(), CommandError::StaleRevision { current: rev });
    let resolved = session.execute(RESOLVE_PAIR_CLASS, &json!({"pair":pair,"expected_revision":rev,"result_revision":max_u64})).unwrap();
    assert_eq!(resolved["pair_class_resolution"]["stale"], true);

    // 2^64, fractional/exponent tokens, negative, null, and strings are refused as InvalidParams
    // across apply, preview (dry_run), and resolve (both expected_revision and result_revision).
    for raw in ["18446744073709551616", "1.0", "1e0", "1.5", "-1", "null", "\"1\"", "true"] {
        let bad: Value = serde_json::from_str(raw).unwrap();
        let set_args = json!({"class":class,"name":"Next","priority":0,"pairs":[pair],"expected_revision":bad});
        let set_dry = json!({"class":class,"name":"Next","priority":0,"pairs":[pair],"expected_revision":bad,"dry_run":true});
        let rem_args = json!({"class":class,"expected_revision":bad});
        let rem_dry = json!({"class":class,"expected_revision":bad,"dry_run":true});
        let res_exp = json!({"pair":pair,"expected_revision":bad});
        let res_prior = json!({"pair":pair,"expected_revision":rev,"result_revision":bad});
        assert!(matches!(session.apply(SET_PAIR_CLASS, &set_args), Err(CommandError::InvalidParams(_))), "set {raw}");
        assert!(matches!(session.execute(SET_PAIR_CLASS, &set_dry), Err(CommandError::InvalidParams(_))), "set dry {raw}");
        assert!(matches!(session.apply(REMOVE_PAIR_CLASS, &rem_args), Err(CommandError::InvalidParams(_))), "remove {raw}");
        assert!(matches!(session.execute(REMOVE_PAIR_CLASS, &rem_dry), Err(CommandError::InvalidParams(_))), "remove dry {raw}");
        assert!(matches!(session.execute(RESOLVE_PAIR_CLASS, &res_exp), Err(CommandError::InvalidParams(_))), "resolve exp {raw}");
        assert!(matches!(session.execute(RESOLVE_PAIR_CLASS, &res_prior), Err(CommandError::InvalidParams(_))), "resolve prior {raw}");
    }
    assert_eq!(session.revision(), rev);
    assert!(Arc::ptr_eq(&session.snapshot().unwrap(), &snapshot));
    assert_eq!([session.undo.len(), session.redo.len()], history);
}

/// Removing an ordinary net class with explicit `rebind` rewrites referencing pair classes
/// atomically, updates resolved fallback dimensions, round-trips native docs, and restores
/// the original reference and bytes on Undo.
#[test]
fn net_class_remove_rebind_updates_pair_class_reference_and_undoes() {
    let (mut session, pair) = fixture(true);
    apply(&mut session, net_classes::CREATE, json!({"name":"OldClass","rules":{"preferred_track_width_nm":160_000}}));
    apply(&mut session, net_classes::CREATE, json!({"name":"NewClass","rules":{"preferred_track_width_nm":220_000}}));
    let defs = &session.project().unwrap().net_classes().definitions;
    let old_class = defs.iter().find(|class| class.name == "OldClass").unwrap().id;
    let new_class = defs.iter().find(|class| class.name == "NewClass").unwrap().id;
    let pair_class = Uuid::from_u128(1);
    apply(&mut session, SET_PAIR_CLASS, json!({"class":pair_class,"name":"USB","priority":1,"net_class":old_class,"pairs":[pair]}));

    let before_docs = encode_documents(session.snapshot().unwrap()).unwrap();
    let before_res = resolve(&mut session, pair, json!({}));
    assert_eq!(before_res["classes"][0]["net_class"], json!(old_class));
    assert_eq!(before_res["width_nm"]["value_nm"], 160_000);
    assert_eq!(before_res["width_nm"]["source"], "net_class");
    assert_eq!(before_res["width_nm"]["winner"], json!(old_class));

    apply(&mut session, net_classes::REMOVE, json!({"class":old_class,"rebind":new_class}));
    assert_eq!(session.project().unwrap().net_classes().pair_classes[0].net_class, Some(new_class));
    let after_res = resolve(&mut session, pair, json!({}));
    assert_eq!(after_res["classes"][0]["net_class"], json!(new_class));
    assert_eq!(after_res["width_nm"]["value_nm"], 220_000);
    assert_eq!(after_res["width_nm"]["source"], "net_class");
    assert_eq!(after_res["width_nm"]["winner"], json!(new_class));

    let rebound_docs = encode_documents(session.snapshot().unwrap()).unwrap();
    assert_eq!(encode_documents(decode_documents(&rebound_docs).unwrap()).unwrap(), rebound_docs);

    apply(&mut session, "edit.undo", json!({}));
    assert_eq!(session.project().unwrap().net_classes().pair_classes[0].net_class, Some(old_class));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before_docs);
    let undone_res = resolve(&mut session, pair, json!({}));
    assert_eq!(undone_res["width_nm"]["value_nm"], 160_000);
    assert_eq!(undone_res["width_nm"]["winner"], json!(old_class));
}
