use super::*;
use crate::{
    INITIALIZE_BOARD_SETUP,
    schematic::{MAX_CENTER_NM, Point},
};

fn pt(x_nm: i64, y_nm: i64) -> Value {
    json!({"x_nm":x_nm,"y_nm":y_nm})
}

fn rect(x0: i64, y0: i64, x1: i64, y1: i64) -> Value {
    json!({"min":pt(x0, y0),"max":pt(x1, y1)})
}

fn with_priority(mut draft: Value, priority: u32) -> Value {
    draft["priority"] = json!(priority);
    draft
}

#[test]
fn kind_and_region_terms_round_trip_and_select_format_5() {
    let mut s = board_fixture();
    let board = board_id(&s);
    let base_before = encode_documents(s.snapshot().unwrap()).unwrap();
    let base_rule = create(&mut s, definition("Base", "clearance_nm", json!({}), 200_000));
    assert_eq!(content_format(s.project().unwrap().design_rules()), FORMAT);
    let earlier = encode_documents(s.snapshot().unwrap()).unwrap();
    let earlier_text = String::from_utf8(earlier[ENTRY_POINT].clone()).unwrap();
    assert!(earlier_text.contains(&format!("\"design_rules\": {{\"format\":\"{FORMAT}\"")), "{earlier_text}");
    assert!(!earlier_text.contains("\"sets\""), "{earlier_text}");

    // Unsorted object_kinds and regions are canonicalized on create; reordering on update is a no-op.
    let scope = json!({
        "boards":[board],
        "object_kinds":["zone","track","via"],
        "regions":[rect(5_000_000, 0, 10_000_000, 2_000_000), rect(0, 0, 1_000_000, 1_000_000)]
    });
    let id = create(&mut s, definition("Filtered", "clearance_nm", scope, 350_000));
    assert_eq!(content_format(s.project().unwrap().design_rules()), TERM_FORMAT);
    let listed = inspect(&mut s);
    let saved = listed.as_array().unwrap().iter().find(|r| r["id"] == json!(id)).unwrap();
    assert_eq!(saved["scope"]["object_kinds"], json!(["track", "via", "zone"]));
    assert_eq!(saved["scope"]["regions"], json!([rect(0, 0, 1_000_000, 1_000_000), rect(5_000_000, 0, 10_000_000, 2_000_000)]));
    assert_eq!(reopen(&s), rules(&s));

    let rev = s.revision();
    let reordered = json!({
        "boards":[board],
        "object_kinds":["via","zone","track"],
        "regions":[rect(5_000_000, 0, 10_000_000, 2_000_000), rect(0, 0, 1_000_000, 1_000_000)]
    });
    edit(&mut s, UPDATE, json!({"rule":id,"definition":definition("Filtered", "clearance_nm", reordered, 350_000)})).unwrap();
    assert_eq!(s.revision(), rev);

    // Format /5 is selected and carries the sets array; earlier labels and overstated /5 are refused.
    let docs = encode_documents(s.snapshot().unwrap()).unwrap();
    let text = String::from_utf8(docs[ENTRY_POINT].clone()).unwrap();
    assert!(text.contains(&format!("\"design_rules\": {{\"format\":\"{TERM_FORMAT}\"")), "{text}");
    assert!(text.contains(",\"sets\":[]},\n"), "{text}");

    let catalog = |rules: Vec<Rule>, sets: Vec<Arc<RuleSet>>| Catalog { rules: rules.into_iter().map(Arc::new).collect(), sets };
    let refuse = |encoded: String| decode(serde_json::from_str(&encoded).unwrap()).unwrap_err();
    let inline = Rule::clone(&project_rule(1));
    let mut layered = Rule::clone(&project_rule(2));
    layered.scope.layer_group = Some(LayerGroup::Outer);
    let mut kind_only = Rule::clone(&project_rule(3));
    kind_only.scope.object_kinds = Some(vec![ObjectKind::Track]);
    let mut region_only = Rule::clone(&project_rule(4));
    region_only.scope.boards = Some(vec![board]);
    region_only.scope.regions = Some(vec![Region { min: Point { x_nm: 0, y_nm: 0 }, max: Point { x_nm: 0, y_nm: 0 } }]);
    let set = Arc::new(RuleSet { id: Uuid::from_u128(7), revision: 1, name: "Iso".into(), values: [(Property::ClearanceNm, 300_000)].into() });

    for (rule_list, sets) in [
        (vec![kind_only.clone()], Vec::new()),
        (vec![region_only.clone()], Vec::new()),
        (vec![inline.clone(), layered.clone(), kind_only], vec![set.clone()]),
    ] {
        let cat = catalog(rule_list, sets);
        assert_eq!(content_format(&cat.rules), TERM_FORMAT);
        assert_eq!(cat.format(), TERM_FORMAT);
        let encoded = encode(&cat).unwrap();
        let record: Record = serde_json::from_str(&encoded).unwrap();
        assert_eq!(record.format, TERM_FORMAT);
        assert_eq!(record.content_format(), Some(TERM_FORMAT));
        assert!(record.sets.is_some());
        assert_eq!(&decode(record).unwrap(), &cat);
        for earlier_fmt in [LAYER_FORMAT, SET_FORMAT] {
            assert!(refuse(encoded.replace(TERM_FORMAT, earlier_fmt)).contains(TERM_FORMAT));
        }
        if encoded.contains(",\"sets\":[]") {
            assert!(!refuse(encoded.replace(",\"sets\":[]", "")).is_empty());
            for earlier_fmt in [NET_FORMAT, FORMAT] {
                let understated = encoded.replace(TERM_FORMAT, earlier_fmt).replace(",\"sets\":[]", "");
                assert!(refuse(understated).contains(TERM_FORMAT));
            }
        }
    }

    for (cat, actual) in [
        (catalog(vec![inline.clone()], Vec::new()), FORMAT),
        (catalog(vec![inline.clone(), layered], Vec::new()), LAYER_FORMAT),
        (catalog(vec![inline], vec![set]), SET_FORMAT),
    ] {
        let encoded = encode(&cat).unwrap();
        let overstated = if actual == FORMAT {
            encoded.replace(actual, TERM_FORMAT).replacen("\n  ]}", "\n  ],\"sets\":[]}", 1)
        } else {
            encoded.replace(actual, TERM_FORMAT)
        };
        assert!(refuse(overstated).contains(TERM_FORMAT));
    }

    // Removing the filtered rule returns to /1 byte-identically; removing the base rule omits design_rules.
    edit(&mut s, REMOVE, json!({"rule":id})).unwrap();
    assert_eq!(content_format(s.project().unwrap().design_rules()), FORMAT);
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), earlier);
    edit(&mut s, REMOVE, json!({"rule":base_rule})).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), base_before);
}

#[test]
fn kind_and_region_terms_filter_combined_matches_and_nonmatches_without_changing_rank_or_bypassing_constraints() {
    let mut s = board_fixture();
    edit(&mut s, INITIALIZE_BOARD_SETUP, json!({"copper_layers":4})).unwrap();
    let board = board_id(&s);
    let layers: Vec<_> = s.project().unwrap().board_setup().unwrap().copper_stack().map(|c| c.layer).collect();
    let project_plain = create(&mut s, definition("Project plain", "clearance_nm", json!({}), 100_000));
    let plain = create(&mut s, definition("Board plain", "clearance_nm", json!({"boards":[board]}), 150_000));
    let combined = create(
        &mut s,
        with_priority(
            definition(
                "Combined filter",
                "clearance_nm",
                json!({
                    "boards":[board],
                    "layer_group":"outer",
                    "object_kinds":["track","pad"],
                    "regions":[rect(0, 0, 1_000_000, 1_000_000), rect(5_000_000, 5_000_000, 5_000_000, 5_000_000)]
                }),
                400_000,
            ),
            1,
        ),
    );
    assert_eq!(rules(&s).iter().find(|r| r.id == combined).unwrap().scope.level(), Level::Board);

    let resolve = |s: &mut Session, layer: Option<Uuid>, kind: Option<&str>, at: Option<Value>| -> Value {
        let mut q = json!({"board":board,"kind":"clearance_nm","mode":"full"});
        if let Some(l) = layer {
            q["layer"] = json!(l);
        }
        if let Some(k) = kind {
            q["object_kind"] = json!(k);
        }
        if let Some(p) = at {
            q["at"] = p;
        }
        s.execute(INSPECT, &json!({"resolve":q})).unwrap()
    };

    // Full combined match: inside first rect, on corner, on edge, and on degenerate point rect.
    for (kind, point) in [("track", pt(500_000, 500_000)), ("pad", pt(0, 0)), ("track", pt(1_000_000, 500_000)), ("pad", pt(5_000_000, 5_000_000))] {
        let res = resolve(&mut s, Some(layers[0]), Some(kind), Some(point));
        assert_eq!(res["level"], json!("board"));
        assert_eq!(res["winner"]["id"], json!(combined));
    }

    // Any failing term in the AND falls back to the plain board rule.
    for (layer, kind, point) in [
        (Some(layers[1]), Some("track"), Some(pt(500_000, 500_000))),     // inner layer != outer
        (Some(layers[0]), Some("via"), Some(pt(500_000, 500_000))),       // wrong object kind
        (Some(layers[0]), Some("track"), Some(pt(1_000_001, 500_000))),   // 1 nm outside rect
        (Some(layers[0]), Some("track"), Some(pt(5_000_001, 5_000_000))), // 1 nm outside point rect
        (None, Some("track"), Some(pt(500_000, 500_000))),                // omitted layer skips layer_group
        (Some(layers[0]), None, Some(pt(500_000, 500_000))),              // omitted object_kind skips object_kinds
        (Some(layers[0]), Some("track"), None),                           // omitted at skips regions
    ] {
        let res = resolve(&mut s, layer, kind, point);
        assert_eq!(res["winner"]["id"], json!(plain));
    }

    // Precedence is unchanged: a higher-level kind-scoped rule is skipped when object_kind is omitted,
    // and at the same level/layer_rank/priority, minimum bounds tighten instead of letting UUID pick a looser value.
    let tighter =
        create(&mut s, definition("Same-rank tighter kind rule", "clearance_nm", json!({"boards":[board],"object_kinds":["via"]}), 500_000));
    let looser = create(&mut s, definition("Same-rank looser kind rule", "clearance_nm", json!({"boards":[board],"object_kinds":["via"]}), 120_000));
    let tied_via = resolve(&mut s, None, Some("via"), None);
    assert_eq!(tied_via["winner"]["id"], json!(tighter));
    assert_eq!(tied_via["winner"]["value_nm"], json!(500_000));
    assert_eq!(tied_via["contributors"].as_array().unwrap().len(), 3);
    assert_ne!(looser, tighter);

    // Removing the board plain rule shows that an omitted object_kind skips higher-level kind-scoped
    // board rules and falls back to the project-level plain rule.
    edit(&mut s, REMOVE, json!({"rule":plain})).unwrap();
    let fallback = resolve(&mut s, None, None, None);
    assert_eq!(fallback["level"], json!("project"));
    assert_eq!(fallback["winner"]["id"], json!(project_plain));

    // Equal-ranked conflicting preferences produce an explicit conflict without UUID picking a winner.
    create(&mut s, definition("Pref A", "preferred_track_width_nm", json!({"boards":[board],"object_kinds":["track"]}), 200_000));
    create(&mut s, definition("Pref B", "preferred_track_width_nm", json!({"boards":[board],"regions":[rect(0, 0, 1_000_000, 1_000_000)]}), 300_000));
    let conflict = s
        .execute(INSPECT, &json!({"resolve":{"board":board,"object_kind":"track","at":pt(100, 100),"kind":"preferred_track_width_nm","mode":"full"}}))
        .unwrap();
    assert_eq!(conflict["level"], json!("board"));
    assert!(conflict["winner"].is_null());
    assert_eq!(conflict["conflicts"].as_array().unwrap().len(), 1);
}

#[test]
fn invalid_kind_and_region_scopes_and_queries_are_refused_before_lookup() {
    let mut s = board_fixture();
    let board = board_id(&s);
    let a = class(&mut s, "A");
    let b = class(&mut s, "B");
    let rule = create(&mut s, definition("Base", "clearance_nm", json!({}), 200_000));
    let revision = s.revision();
    let over_regions: Vec<_> = (0..=MAX_SCOPE_REGIONS as i64).map(|i| rect(i, 0, i, 0)).collect();
    let bad_scopes = [
        json!({"object_kinds":[]}),
        json!({"object_kinds":["track","track"]}),
        json!({"object_kinds":["track","arc","via","pad","zone","track"]}),
        json!({"object_kinds":["tracks"]}),
        json!({"object_kinds":["TRACK"]}),
        json!({"object_kinds":[{"track":null}]}),
        json!({"object_kinds":null}),
        json!({"regions":[]}),
        json!({"boards":[board],"regions":[]}),
        json!({"boards":[board],"regions":over_regions}),
        json!({"boards":[board],"regions":[rect(0, 0, 10, 10), rect(0, 0, 10, 10)]}),
        json!({"boards":[board],"regions":[rect(10, 0, 5, 10)]}),
        json!({"boards":[board],"regions":[rect(0, 10, 10, 5)]}),
        json!({"boards":[board],"regions":[rect(-MAX_CENTER_NM - 1, 0, 0, 0)]}),
        json!({"boards":[board],"regions":[rect(0, 0, MAX_CENTER_NM + 1, 0)]}),
        json!({"boards":[board],"regions":[[pt(0, 0), pt(10, 10)]]}),
        json!({"boards":[board],"regions":[{"min":[0, 0],"max":pt(10, 10)}]}),
        json!({"boards":[board],"regions":null}),
        json!({"regions":[rect(0, 0, 10, 10)]}),
        json!({"boards":[board, Uuid::from_u128(99)],"regions":[rect(0, 0, 10, 10)]}),
        json!({"class_pair":[a, b],"object_kinds":["track"]}),
        json!({"class_pair":[a, b],"boards":[board],"regions":[rect(0, 0, 10, 10)]}),
    ];
    let create_cmd = crate::command(CREATE).unwrap();
    let update_cmd = crate::command(UPDATE).unwrap();
    for scope in bad_scopes {
        let bad = definition("Bad", "clearance_nm", scope.clone(), 200_000);
        let create_params = json!({"expected_revision":revision,"definition":bad});
        let update_params = json!({"expected_revision":revision,"rule":rule,"definition":bad});
        assert!(matches!(crate::check_params(create_cmd, &create_params), Err(CommandError::InvalidParams(_))), "create check {scope}");
        assert!(matches!(s.apply(CREATE, &create_params), Err(CommandError::InvalidParams(_))), "create apply {scope}");
        assert!(matches!(crate::check_params(update_cmd, &update_params), Err(CommandError::InvalidParams(_))), "update check {scope}");
        assert!(matches!(s.apply(UPDATE, &update_params), Err(CommandError::InvalidParams(_))), "update apply {scope}");
    }

    let inspect_cmd = crate::command(INSPECT).unwrap();
    for resolve in [
        json!({"board":board,"object_kind":"tracks","kind":"clearance_nm","mode":"full"}),
        json!({"board":board,"object_kind":"TRACK","kind":"clearance_nm","mode":"full"}),
        json!({"board":board,"object_kind":null,"kind":"clearance_nm","mode":"full"}),
        json!({"board":board,"at":null,"kind":"clearance_nm","mode":"full"}),
        json!({"board":board,"at":[0, 0],"kind":"clearance_nm","mode":"full"}),
        json!({"board":board,"at":pt(MAX_CENTER_NM + 1, 0),"kind":"clearance_nm","mode":"full"}),
        json!({"board":board,"at":pt(0, -MAX_CENTER_NM - 1),"kind":"clearance_nm","mode":"full"}),
    ] {
        let params = json!({"resolve":resolve});
        assert!(matches!(crate::check_params(inspect_cmd, &params), Err(CommandError::InvalidParams(_))), "inspect check {resolve}");
        assert!(matches!(s.execute(INSPECT, &params), Err(CommandError::InvalidParams(_))), "inspect exec {resolve}");
    }
    assert_eq!(s.revision(), revision);
}

#[test]
fn region_rules_survive_new_from_template_and_remap_legacy_board() {
    let mut s = board_fixture();
    let board = board_id(&s);
    let scope = json!({
        "boards":[board],
        "object_kinds":["track","via"],
        "regions":[rect(100_000, 200_000, 900_000, 800_000)]
    });
    create(&mut s, definition("Region rule", "clearance_nm", scope, 300_000));
    let template = s.snapshot().unwrap();
    let copy = crate::persistence::start_from_template(&template, "Copy", &crate::parameters::Parameters::new()).unwrap();
    assert_ne!(copy.id(), template.id());
    assert_eq!(copy.board_target().unwrap().board, board);
    let reopened = decode_documents(&encode_documents(copy).unwrap()).unwrap();
    assert_eq!(owned(&reopened), owned(&template));

    // A legacy board derives its ID from the project ID, so template copy remaps boards while keeping regions.
    let mut historical = Project::clone(&crate::persistence::diagnostic_snapshot(board_fixture().snapshot().unwrap()));
    historical.layout = None;
    historical.numeric_id_high_water = None;
    Arc::make_mut(&mut historical.board).ownership = crate::board::identity::Ownership::Legacy;
    let historical_docs = crate::persistence::historical_documents(Arc::new(historical), "pcbcraft-project/6");
    let mut legacy = Session::default();
    legacy.open_snapshot(decode_documents(&historical_docs).unwrap());
    let legacy_board = board_id(&legacy);
    let legacy_scope = json!({
        "boards":[legacy_board],
        "object_kinds":["track","via"],
        "regions":[rect(100_000, 200_000, 900_000, 800_000)]
    });
    create(&mut legacy, definition("Legacy region rule", "clearance_nm", legacy_scope, 300_000));
    let adopted = legacy.snapshot().unwrap();
    let legacy_copy = crate::persistence::start_from_template(&adopted, "Copy", &crate::parameters::Parameters::new()).unwrap();
    let copied_board = legacy_copy.board_target().unwrap().board;
    assert_ne!(copied_board, legacy_board);
    let mut expected = owned(&adopted);
    expected[0].scope.boards = Some(vec![copied_board]);
    let legacy_reopened = decode_documents(&encode_documents(legacy_copy).unwrap()).unwrap();
    assert_eq!(owned(&legacy_reopened), expected);
}
