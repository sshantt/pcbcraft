use super::*;
use crate::{
    ASSIGN_FOOTPRINT, PLACE_ASSIGNED_FOOTPRINT, PLACE_RESISTOR, Session,
    authoring::Item,
    board::{
        definition::{
            CURRENT_FORMAT, LAYER_PADSTACK_FORMAT, NET_TIE_FORMAT, PADSTACK_FORMAT, POLYGON_PAD_FORMAT, USER_ARTWORK_FORMAT, WINDOWED_PASTE_FORMAT,
            read_saved,
        },
        update::INITIALIZE_BASELINE,
    },
    persistence::{decode_documents, encode_documents},
};
use serde_json::{Value, json};

/// A synthetic two-pad net tie, 1.0 mm apart, with pads 1 and 2 declared as joined. The copper
/// between them is not modelled here; this record only declares which pads the tie joins.
fn tie_definition() -> Value {
    let pad = |number: &str, x_nm: i64| {
        json!({"number":number,"center":{"x_nm":x_nm,"y_nm":0},"width_nm":600_000,"height_nm":600_000,
            "rotation":0,"shape":"rectangle","copper":"component_side"})
    };
    json!({
        "format":NET_TIE_FORMAT,"library":"tie-fixture","id":"tie-2","revision":1,
        "name":"Synthetic two-pad net tie","license":"MIT OR Apache-2.0",
        "source":{"kind":"original","reference":"test fixture","locator":"net-tie tests"},
        "pads":[pad("1", -500_000), pad("2", 500_000)],"graphics":[],
        "net_tie":{"pads":["1","2"]}
    })
}

/// Load the tie through a library source, name the two resistor pins GND_A and GND_B, then
/// assign and place the tie footprint with the shared commands.
fn tied_board() -> Session {
    board_using_tie(tie_definition(), json!({"1":"1","2":"2"}), json!([]))
}

/// Use the public loader and assignment commands for each physical pad fixture.
fn board_using_tie(definition: Value, mapping: Value, unconnected: Value) -> Session {
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    session.execute("library.load_source", &load_parameters(&definition)).unwrap();
    session.apply(PLACE_RESISTOR, &json!({"x_nm":0,"y_nm":0,"expected_revision":session.revision()})).unwrap();
    let symbol = &session.project().unwrap().symbols[0];
    let (component, pins) = (symbol.component_id(), symbol.pins());
    for (name, pin) in [("GND_A", pins[0]), ("GND_B", pins[1])] {
        session
            .apply(
                crate::net_labels::ADD,
                &json!({"name":name,"style":"global","x_nm":pin.x_nm,"y_nm":pin.y_nm,"expected_revision":session.revision()}),
            )
            .unwrap();
    }
    session
        .apply(
            ASSIGN_FOOTPRINT,
            &json!({"component":component,"library":"tie-fixture","definition":"tie-2","definition_revision":1,
                "mapping":mapping,"unconnected_pads":unconnected,"expected_revision":session.revision()}),
        )
        .unwrap();
    session
        .apply(PLACE_ASSIGNED_FOOTPRINT, &json!({"component":component,"x_nm":10_000_000,"y_nm":10_000_000,"expected_revision":session.revision()}))
        .unwrap();
    session
}

/// Native commands accept the same document that the offline checker validates.
fn load_parameters(definition: &Value) -> Value {
    let manifest = json!({"format":crate::library::LIBRARY_FORMAT,"id":"tie-fixture","name":"Net-tie fixture","license":"MIT OR Apache-2.0"});
    json!({"source":"tie-fixture","documents":{
        "library.json":manifest.to_string(),"footprints/tie-2.json":definition.to_string()
    }})
}

/// Extend the same definition to the requested number of distinct, ordered pads.
fn tie_with_pads(count: usize) -> Value {
    let mut item = tie_definition();
    let template = item["pads"][0].clone();
    let numbers: Vec<_> = (1..=count).map(|n| n.to_string()).collect();
    item["pads"] = json!(
        numbers
            .iter()
            .map(|number| {
                let mut pad = template.clone();
                pad["number"] = json!(number);
                pad
            })
            .collect::<Vec<_>>()
    );
    item["net_tie"]["pads"] = json!(numbers);
    item
}

fn ties(session: &Session) -> Vec<NetTieView> {
    let project = session.project().unwrap();
    project.board_view(project.board_target().unwrap()).unwrap().net_ties()
}

fn expected_tie(session: &Session) -> Value {
    let footprint = &session.inspect()["project"]["board"]["footprints"][0];
    json!([{
        "footprint":footprint["id"],"component":footprint["component"],"reference":"R1",
        "pads":[{"pad":"1","net":"GND_A"},{"pad":"2","net":"GND_B"}],"nets":["GND_A","GND_B"]
    }])
}

/// Done test: the two-pad tie between GND_A and GND_B loads, and the board's connectivity
/// query lists it with both nets, before and after the board accepts its connectivity. The
/// two nets stay separate nets.
#[test]
fn two_pad_tie_is_listed_with_both_nets_in_the_connectivity_query() {
    let mut session = tied_board();
    let expected = expected_tie(&session);
    assert_eq!(json!(ties(&session)), expected);
    assert_eq!(session.inspect()["project"]["board"]["netlist"]["net_ties"], expected);
    assert_eq!(session.inspect()["project"]["board"]["footprints"][0]["net_tie"], json!({"pads":["1","2"]}));

    session.apply(INITIALIZE_BASELINE, &json!({"expected_revision":session.revision()})).unwrap();
    let netlist = session.inspect()["project"]["board"]["netlist"].clone();
    assert_eq!(netlist["basis"], "accepted");
    assert_eq!(netlist["net_ties"], expected);
    let names: Vec<_> = netlist["nets"].as_array().unwrap().iter().map(|net| net["name"].clone()).collect();
    assert!(names.contains(&json!("GND_A")) && names.contains(&json!("GND_B")), "the tie must not merge its nets: {names:?}");
}

/// The declaration survives the native project codecs unchanged.
#[test]
fn net_tie_declaration_survives_native_reopen() {
    let session = tied_board();
    let documents = encode_documents(session.snapshot().unwrap()).unwrap();
    let reopened = decode_documents(&documents).unwrap();
    assert_eq!(encode_documents(reopened.clone()).unwrap(), documents);
    let definition = reopened.board.definitions.values().next().unwrap();
    assert_eq!(definition.net_tie.as_ref().unwrap().pads, ["1", "2"]);
}

/// Boards without a net-tie placement keep their earlier connectivity record.
#[test]
fn boards_without_ties_omit_the_list() {
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    session.apply(PLACE_RESISTOR, &json!({"x_nm":0,"y_nm":0,"expected_revision":session.revision()})).unwrap();
    assert!(ties(&session).is_empty());
    assert!(session.inspect()["project"]["board"]["netlist"].get("net_ties").is_none());
}

fn read(document: &Value) -> Result<std::sync::Arc<crate::board::definition::FootprintDefinition>, String> {
    read_saved(&serde_json::to_vec(document).unwrap())
}

/// The declaration needs its own format, two or more distinct pads of the footprint, and a
/// record rather than null.
#[test]
fn declarations_are_checked_against_format_and_pads() {
    assert!(read(&tie_definition()).unwrap().is_net_tie());
    for format in [
        "pcbcraft-footprint/1",
        "pcbcraft-footprint/6",
        CURRENT_FORMAT,
        PADSTACK_FORMAT,
        LAYER_PADSTACK_FORMAT,
        POLYGON_PAD_FORMAT,
        USER_ARTWORK_FORMAT,
        WINDOWED_PASTE_FORMAT,
    ] {
        let mut earlier = tie_definition();
        earlier["format"] = json!(format);
        assert_eq!(read(&earlier).unwrap_err(), format!("a net-tie declaration requires footprint format {NET_TIE_FORMAT}"));
    }
    let mut combined = tie_definition();
    combined["orientation"] = json!({"polarized": true, "pin_1": "1", "zero": "ipc-7351"});
    let definition = read(&combined).unwrap();
    assert!(definition.is_net_tie());
    assert_eq!(serde_json::to_value(definition.as_ref()).unwrap(), combined);
    let mut with_stack = tie_definition();
    with_stack["pads"][0]["pad_stack"] = json!({"mounting_mask":{"kind":"omitted"}});
    let stacked = read(&with_stack).unwrap();
    assert!(stacked.is_net_tie());
    assert!(stacked.has_padstacks());
    assert_eq!(serde_json::to_value(stacked.as_ref()).unwrap(), with_stack);
    let mut undeclared = tie_definition();
    undeclared.as_object_mut().unwrap().remove("net_tie");
    assert_eq!(read(&undeclared).unwrap_err(), format!("footprint format {NET_TIE_FORMAT} requires a net-tie declaration"));
    for (pads, error) in [
        (json!(["1"]), "a net tie joins at least two pads"),
        (json!(["1", "1"]), "net-tie pad 1 is listed more than once"),
        (json!(["1", "3"]), "net-tie pad 3 is not a pad of this footprint"),
    ] {
        let mut invalid = tie_definition();
        invalid["net_tie"]["pads"] = pads;
        assert_eq!(read(&invalid).unwrap_err(), error);
    }
    for malformed in [Value::Null, json!([["1", "2"]])] {
        let mut invalid = tie_definition();
        invalid["net_tie"] = malformed;
        let error = read(&invalid).unwrap_err();
        assert!(error.contains("expected a net-tie object"), "{error}");
    }
}

/// The library loader reports the bad item and never changes the authored snapshot or its history.
#[test]
fn library_load_reports_dangling_tie_pad_without_a_project_edit() {
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board": true})).unwrap();
    session.apply(PLACE_RESISTOR, &json!({"x_nm":0,"y_nm":0,"expected_revision":session.revision()})).unwrap();
    let mut invalid = tie_definition();
    invalid["net_tie"]["pads"] = json!(["1", "3"]);
    let before = session.snapshot().unwrap();
    let state = (session.revision(), session.undo.len(), session.redo.len());
    let result = session.execute("library.load_source", &load_parameters(&invalid)).unwrap();
    let source = result.as_array().unwrap().iter().find(|row| row["source"] == "tie-fixture").unwrap();
    assert_eq!(source["footprints"], 0);
    assert!(source["problems"].to_string().contains("net-tie pad 3 is not a pad of this footprint"));
    assert!(std::sync::Arc::ptr_eq(&session.snapshot().unwrap(), &before));
    assert_eq!((session.revision(), session.undo.len(), session.redo.len()), state);
}

/// Preserve a tie across native editor entry points, copies, edits, clearing, and refusals.
#[test]
fn footprint_editor_preserves_a_tie_or_refuses_unsupported_orientation() {
    use crate::authoring::{Action, Kind, Primitive, Session as AuthoringSession};
    let definition = read(&tie_definition()).unwrap();
    for item in [
        Item::from_footprint(&definition).unwrap(),
        Item::edit_footprint(&definition).unwrap(),
        Item::edit_footprint(&definition).unwrap().edit_copy().unwrap(),
    ] {
        assert_eq!(item.net_tie_pads(), ["1", "2"]);
        let encoded = item.encode().unwrap();
        let envelope: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(envelope["format"], "pcbcraft-library-item/13");
        assert_eq!(item.export_native().unwrap()["net_tie"], json!({"pads":["1","2"]}));
        assert_eq!(Item::decode(&encoded).unwrap(), item);
    }
    let mut unsupported = (*definition).clone();
    unsupported.orientation = serde_json::from_value(json!({"polarized":true})).unwrap();
    assert!(Item::edit_footprint(&unsupported).unwrap_err().contains("assembly orientation"));

    // Deleting or renaming a pad referenced by the tie refuses cleanly without mutating state or history.
    let mut editor = AuthoringSession::new(Item::edit_footprint(&definition).unwrap(), false).unwrap();
    let before = editor.snapshot();
    let revision = editor.revision();
    let pad_one_id =
        *before.objects.iter().find_map(|(id, primitive)| matches!(primitive, Primitive::Pad { pad } if pad.number == "1").then_some(id)).unwrap();
    let mut renamed = before.objects[&pad_one_id].clone();
    if let Primitive::Pad { pad } = &mut renamed {
        pad.number = "9".into();
    }
    for action in [Action::Delete { objects: vec![pad_one_id] }, Action::Replace { object: pad_one_id, primitive: renamed }] {
        assert_eq!(editor.execute(revision, action).unwrap_err(), "net-tie pad 1 is not a pad of this footprint");
        assert_eq!(editor.snapshot(), before);
        assert_eq!(editor.revision(), revision);
        assert!(!editor.can_undo());
        assert!(!editor.can_redo());
    }

    // Clearing the net tie reverts the draft format from /13 back to the ordinary footprint envelope.
    let cleared_rev = editor
        .execute(
            revision,
            Action::Metadata {
                name: before.name.clone(),
                license: before.license.clone(),
                source: before.source.clone(),
                reference_prefix: before.reference_prefix.clone(),
                default_value: before.default_value.clone(),
                symbol_settings: None,
                footprint_reference: None,
                net_tie_pads: Some(Vec::new()),
            },
        )
        .unwrap();
    assert!(editor.snapshot().net_tie_pads().is_empty());
    let cleared_envelope: Value = serde_json::from_slice(&editor.snapshot().encode().unwrap()).unwrap();
    assert_eq!(cleared_envelope["format"], "pcbcraft-library-item/1");
    assert!(cleared_envelope.get("net_tie").is_none());
    assert_eq!(editor.snapshot().export_native().unwrap()["format"], CURRENT_FORMAT);
    editor.execute(cleared_rev, Action::Undo).unwrap();
    assert_eq!(editor.snapshot().net_tie_pads(), ["1", "2"]);
    assert_eq!(editor.snapshot().export_native().unwrap()["format"], NET_TIE_FORMAT);

    // A tie with a per-layer pad stack keeps /13 and /17, and reverts to /9 when the tie is cleared.
    let mut stacked = tie_definition();
    stacked["pads"][0]["pad_stack"] = json!({"mounting_mask":{"kind":"omitted"}});
    let mut stacked_editor = AuthoringSession::new(Item::edit_footprint(&read(&stacked).unwrap()).unwrap(), false).unwrap();
    let stacked_before = stacked_editor.snapshot();
    assert_eq!(serde_json::from_slice::<Value>(&stacked_before.encode().unwrap()).unwrap()["format"], "pcbcraft-library-item/13");
    assert_eq!(stacked_before.export_native().unwrap()["format"], NET_TIE_FORMAT);
    stacked_editor
        .execute(
            0,
            Action::Metadata {
                name: stacked_before.name.clone(),
                license: stacked_before.license.clone(),
                source: stacked_before.source.clone(),
                reference_prefix: stacked_before.reference_prefix.clone(),
                default_value: stacked_before.default_value.clone(),
                symbol_settings: None,
                footprint_reference: None,
                net_tie_pads: Some(Vec::new()),
            },
        )
        .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&stacked_editor.snapshot().encode().unwrap()).unwrap()["format"], "pcbcraft-library-item/9");
    assert_eq!(stacked_editor.snapshot().export_native().unwrap()["format"], LAYER_PADSTACK_FORMAT);

    // Draft decode refuses explicit null net_tie and rejects net-tie format on symbols.
    let mut null_tie: Value = serde_json::from_slice(&before.encode().unwrap()).unwrap();
    null_tie["net_tie"] = Value::Null;
    assert!(Item::decode(&serde_json::to_vec(&null_tie).unwrap()).unwrap_err().contains("expected a net-tie object"));

    let mut symbol_editor = AuthoringSession::new(Item::new(Kind::Symbol).unwrap(), false).unwrap();
    let sym_before = symbol_editor.snapshot();
    assert_eq!(
        symbol_editor
            .execute(
                0,
                Action::Metadata {
                    name: sym_before.name.clone(),
                    license: "MIT OR Apache-2.0".into(),
                    source: sym_before.source.clone(),
                    reference_prefix: sym_before.reference_prefix.clone(),
                    default_value: sym_before.default_value.clone(),
                    symbol_settings: None,
                    footprint_reference: None,
                    net_tie_pads: Some(vec!["1".into(), "2".into()]),
                },
            )
            .unwrap_err(),
        "Net ties require a footprint document."
    );
    assert_eq!(symbol_editor.snapshot(), sym_before);
    assert_eq!(symbol_editor.revision(), 0);

    let mut bad_symbol = Item::new(Kind::Symbol).unwrap();
    bad_symbol.license = "MIT OR Apache-2.0".into();
    let mut bad_symbol_json: Value = serde_json::from_slice(&bad_symbol.encode().unwrap()).unwrap();
    bad_symbol_json["format"] = json!("pcbcraft-library-item/13");
    assert_eq!(Item::decode(&serde_json::to_vec(&bad_symbol_json).unwrap()).unwrap_err(), "Invalid or oversized native library item.");
}

/// Fan-out preserves both pad rows but deduplicates the net names, and never invents a net for pad 4.
#[test]
fn tie_query_projects_repeated_and_unmapped_pads() {
    let mut session = board_using_tie(tie_with_pads(4), json!({"1":["1","2"],"2":"3"}), json!(["4"]));
    let expected = json!([{"pad":"1","net":"GND_A"},{"pad":"2","net":"GND_A"},{"pad":"3","net":"GND_B"},{"pad":"4","net":null}]);
    for accepted in [false, true] {
        if accepted {
            session.apply(INITIALIZE_BASELINE, &json!({"expected_revision":session.revision()})).unwrap();
        }
        let tie = &session.inspect()["project"]["board"]["netlist"]["net_ties"][0];
        assert_eq!(tie["pads"], expected);
        assert_eq!(tie["nets"], json!(["GND_A", "GND_B"]));
    }
}

/// Retain the sendback's projection as a test oracle: resolve full geometry, then scan its pads.
fn scan_ties_with_geometry(view: BoardView<'_>) -> Vec<NetTieView> {
    let board = &view.project().board;
    let ids = board
        .footprints()
        .iter()
        .filter(|placement| board.definition_for(placement).is_some_and(|definition| definition.is_net_tie()))
        .map(|placement| format!("footprint-{}", placement.id))
        .collect();
    view.footprints_for_ids(&ids)
        .filter_map(|footprint| {
            let placement = view.placement(&footprint.id)?;
            let tie = board.definition_for(placement)?.net_tie.as_ref()?;
            let pads: Vec<_> = tie
                .pads
                .iter()
                .map(|number| TiedPad {
                    pad: number.clone(),
                    net: footprint.pads.iter().find(|pad| &pad.number == number).and_then(|pad| pad.net.clone()),
                })
                .collect();
            let nets = pads.iter().filter_map(|pad| pad.net.clone()).collect::<BTreeSet<_>>().into_iter().collect();
            Some((
                placement.id,
                NetTieView { footprint: footprint.id, component: footprint.component, reference: footprint.reference.into_owned(), pads, nets },
            ))
        })
        .collect::<std::collections::BTreeMap<_, _>>()
        .into_values()
        .collect()
}

/// Build a board with `count` identical placements spread cleanly across sheets (<=100 per sheet).
fn board_with_placements(count: usize, definition: Value, mapping: Value, unconnected: Value) -> Session {
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    session.execute("library.load_source", &load_parameters(&definition)).unwrap();
    let per_sheet = 100usize;
    let sheet_count = count.div_ceil(per_sheet).max(1);
    for sheet_idx in 1..sheet_count {
        session
            .apply(crate::sheets::CREATE_SHEET, &json!({"name":format!("Sheet {}", sheet_idx + 1),"expected_revision":session.revision()}))
            .unwrap();
    }
    let sheet_ids: Vec<_> = session.project().unwrap().sheets().map(|sheet| sheet.target.id()).collect();
    let def_id = definition["id"].as_str().unwrap().to_owned();
    let grid = crate::schematic::GRID_NM;
    for idx in 0..count {
        let sheet_idx = idx / per_sheet;
        let local = idx % per_sheet;
        let col = (local % 10) as i64;
        let row = (local / 10) as i64;
        let x_nm = col * 20 * grid;
        let y_nm = row * 4 * grid;
        let sheet = &sheet_ids[sheet_idx];
        session.apply(PLACE_RESISTOR, &json!({"sheet":sheet,"x_nm":x_nm,"y_nm":y_nm,"expected_revision":session.revision()})).unwrap();
        let target = session.project().unwrap().sheets().nth(sheet_idx).unwrap().target;
        let symbol = session.project().unwrap().for_sheet(target).unwrap().symbols().last().unwrap().clone();
        let (component, pins) = (symbol.component_id(), symbol.pins());
        for (name, pin) in [("GND_A", pins[0]), ("GND_B", pins[1])] {
            session
                .apply(
                    crate::net_labels::ADD,
                    &json!({"sheet":sheet,"name":name,"style":"global","x_nm":pin.x_nm,"y_nm":pin.y_nm,"expected_revision":session.revision()}),
                )
                .unwrap();
        }
        session
            .apply(
                ASSIGN_FOOTPRINT,
                &json!({"component":component,"library":"tie-fixture","definition":def_id,"definition_revision":1,
                    "mapping":mapping,"unconnected_pads":unconnected,"expected_revision":session.revision()}),
            )
            .unwrap();
        let bx = (idx % 32) as i64 * 4_000_000;
        let by = (idx / 32) as i64 * 4_000_000;
        session.apply(PLACE_ASSIGNED_FOOTPRINT, &json!({"component":component,"x_nm":bx,"y_nm":by,"expected_revision":session.revision()})).unwrap();
    }
    session
}

/// Compare the sendback and candidate on byte-identical saved documents with fresh and warmed model caches
/// across 1x1024, 32x1024, 1000x2 tie boards, and a 1000-placement no-tie board.
#[test]
fn tie_projection_matched_replay() {
    use std::{io::Write as _, time::Instant};
    let rounds = if cfg!(debug_assertions) { 1 } else { 6 };
    let unconnected_1024 = json!((4..=1024).map(|n| n.to_string()).collect::<Vec<_>>());
    let mut no_tie = tie_definition();
    no_tie.as_object_mut().unwrap().remove("net_tie");
    no_tie["format"] = json!("pcbcraft-footprint/1");

    let scenarios = [
        ("1_x_1024", 1usize, tie_with_pads(1024), json!({"1":["1","2"],"2":"3"}), unconnected_1024.clone(), 1usize, 1024usize),
        ("32_x_1024", 32usize, tie_with_pads(1024), json!({"1":["1","2"],"2":"3"}), unconnected_1024, 32usize, 32 * 1024usize),
        ("1000_x_2", 1000usize, tie_definition(), json!({"1":"1","2":"2"}), json!([]), 1000usize, 2000usize),
        ("1000_no_tie", 1000usize, no_tie, json!({"1":"1","2":"2"}), json!([]), 0usize, 0usize),
    ];

    for (label, count, definition, mapping, unconnected, expected_ties, expected_pads) in scenarios {
        let mut session = board_with_placements(count, definition, mapping, unconnected);
        session.apply(INITIALIZE_BASELINE, &json!({"expected_revision":session.revision()})).unwrap();
        let documents = encode_documents(session.snapshot().unwrap()).unwrap();
        let oracle = ties(&session);
        assert_eq!(oracle.len(), expected_ties);
        assert_eq!(oracle.iter().map(|t| t.pads.len()).sum::<usize>(), expected_pads);
        if let Some(first) = oracle.first() {
            assert_eq!(first.pads[0].net.as_deref(), Some("GND_A"));
            assert_eq!(first.nets, ["GND_A", "GND_B"]);
        }
        let mut samples = Vec::new();
        for round in 0..rounds {
            for before in [round % 2 == 0, round % 2 != 0] {
                let project = decode_documents(&documents).unwrap();
                let view = project.board_view(project.board_target().unwrap()).unwrap();
                for warm in [false, true] {
                    let start = Instant::now();
                    let result = if before { scan_ties_with_geometry(view) } else { view.net_ties() };
                    samples.push((round, before, warm, start.elapsed().as_nanos()));
                    assert_eq!(result, oracle);
                }
            }
        }
        // Retain raw observations in the native diagnostic log; do not gate CI on elapsed time.
        writeln!(
            std::io::stdout().lock(),
            "NET_TIE_PROJECTION {label} ({count} placements, {expected_ties} ties, {expected_pads} tied pads); round,before,warm,ns: {samples:?}"
        )
        .unwrap();
    }
}

/// Limit-sized declarations do linear work, build no geometry, cache live sheet projections once,
/// and skip placement scans entirely on boards without ties.
#[test]
fn tie_query_at_pad_limit_does_not_resolve_geometry() {
    let count = super::super::definition::MAX_PADS;
    let unconnected = json!((3..=count).map(|n| n.to_string()).collect::<Vec<_>>());
    let mut session = board_using_tie(tie_with_pads(count), json!({"1":"1","2":"2"}), unconnected);
    // Live schematic path: 0 geometry resolutions, 1 cached sheet projection, exact pad count visited.
    for _ in 0..2 {
        PAD_MEMBERS_VISITED.set(0);
        LIVE_SHEET_PROJECTIONS.set(0);
        super::super::view::FOOTPRINT_GEOMETRY_RESOLUTIONS.set(0);
        let result = session.inspect();
        let tie = &result["project"]["board"]["netlist"]["net_ties"][0];
        let pads = tie["pads"].as_array().unwrap();
        assert_eq!(pads.len(), count);
        assert_eq!(pads[0], json!({"pad":"1","net":"GND_A"}));
        assert_eq!(pads[1], json!({"pad":"2","net":"GND_B"}));
        assert_eq!(pads[count - 1], json!({"pad":count.to_string(),"net":null}));
        assert_eq!(PAD_MEMBERS_VISITED.get(), count);
        assert_eq!(LIVE_SHEET_PROJECTIONS.get(), 1);
        assert_eq!(super::super::view::FOOTPRINT_GEOMETRY_RESOLUTIONS.get(), 0);
    }

    // Accepted baseline path: 0 geometry resolutions, 1 terminal-net index build, exact pad count visited.
    session.apply(INITIALIZE_BASELINE, &json!({"expected_revision":session.revision()})).unwrap();
    for _ in 0..2 {
        PAD_MEMBERS_VISITED.set(0);
        LIVE_SHEET_PROJECTIONS.set(0);
        super::super::view::FOOTPRINT_GEOMETRY_RESOLUTIONS.set(0);
        super::super::update::TERMINAL_NET_INDEX_BUILDS.set(0);
        let result = session.inspect();
        let tie = &result["project"]["board"]["netlist"]["net_ties"][0];
        let pads = tie["pads"].as_array().unwrap();
        assert_eq!(pads.len(), count);
        assert_eq!(pads[0], json!({"pad":"1","net":"GND_A"}));
        assert_eq!(pads[count - 1], json!({"pad":count.to_string(),"net":null}));
        assert_eq!(PAD_MEMBERS_VISITED.get(), count);
        assert_eq!(LIVE_SHEET_PROJECTIONS.get(), 0);
        assert_eq!(super::super::update::TERMINAL_NET_INDEX_BUILDS.get(), 1);
        assert_eq!(super::super::view::FOOTPRINT_GEOMETRY_RESOLUTIONS.get(), 0);
    }

    // Ordinary board with placed non-tie footprints exits before scanning placements or building indices.
    let mut ordinary = tie_definition();
    ordinary.as_object_mut().unwrap().remove("net_tie");
    ordinary["format"] = json!("pcbcraft-footprint/1");
    let mut no_tie_session = board_with_placements(8, ordinary, json!({"1":"1","2":"2"}), json!([]));
    no_tie_session.apply(INITIALIZE_BASELINE, &json!({"expected_revision":no_tie_session.revision()})).unwrap();
    PLACEMENTS_SCANNED.set(0);
    PAD_MEMBERS_VISITED.set(0);
    super::super::view::FOOTPRINT_GEOMETRY_RESOLUTIONS.set(0);
    super::super::update::TERMINAL_NET_INDEX_BUILDS.set(0);
    assert!(ties(&no_tie_session).is_empty());
    assert_eq!(PLACEMENTS_SCANNED.get(), 0);
    assert_eq!(PAD_MEMBERS_VISITED.get(), 0);
    assert_eq!(super::super::update::TERMINAL_NET_INDEX_BUILDS.get(), 0);
    assert_eq!(super::super::view::FOOTPRINT_GEOMETRY_RESOLUTIONS.get(), 0);
}
