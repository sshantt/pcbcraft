use super::*;
use crate::{INITIALIZE_BOARD_SETUP, SET_BOARD_SETUP};

#[test]
fn layer_edits_follow_the_current_stack_and_round_trip_without_orphaning_selectors() {
    let mut s = board_fixture();
    edit(&mut s, INITIALIZE_BOARD_SETUP, json!({"copper_layers":4})).unwrap();
    let board = board_id(&s);
    let setup = s.project().unwrap().board_setup().unwrap();
    let ids: Vec<_> = setup.copper_stack().map(|c| c.layer).collect();
    let smaller = setup.with_copper_count(2).unwrap();
    let mut draft = json!(setup);
    let user = Uuid::from_u128(123);
    draft["stackup"]["layer_groups"] = json!([{"id":user,"name":"Returns","layers":[ids[1]]}]);
    draft["stackup"]["strata"][2]["role"] = json!("mixed");
    edit(&mut s, SET_BOARD_SETUP, json!({"setup":draft})).unwrap();
    let query = |layer: Uuid| json!({"resolve":{"board":board,"layer":layer,"kind":"clearance_nm","mode":"full"}});
    let rule = |scope| definition("Gap", "clearance_nm", scope, 200_000);
    let id = create(&mut s, rule(json!({"layer":ids[1]})));
    assert_eq!(reopen(&s), rules(&s));
    assert!(edit(&mut s, SET_BOARD_SETUP, json!({"setup":smaller})).is_err());
    for group in [json!("inner"), json!("plane"), json!("signal"), json!(user)] {
        let scope = json!({"layer_group":group});
        edit(&mut s, UPDATE, json!({"rule":id,"definition":rule(scope.clone())})).unwrap();
        assert_eq!(inspect(&mut s)[0]["scope"], scope);
        assert_eq!(s.execute(INSPECT, &query(ids[1])).unwrap()["winner"]["id"], json!(id));
        assert!(s.execute(INSPECT, &query(ids[0])).unwrap()["winner"].is_null());
        assert_eq!(reopen(&s), rules(&s));
    }
    draft["stackup"]["layer_groups"][0]["layers"] = json!([ids[0]]);
    edit(&mut s, SET_BOARD_SETUP, json!({"setup":draft})).unwrap();
    assert!(s.execute(INSPECT, &query(ids[1])).unwrap()["winner"].is_null());
    assert_eq!(s.execute(INSPECT, &query(ids[0])).unwrap()["winner"]["id"], json!(id));
    draft["stackup"]["layer_groups"] = json!([]);
    assert!(edit(&mut s, SET_BOARD_SETUP, json!({"setup":draft})).is_err());
    assert_eq!(reopen(&s), rules(&s));
}

#[test]
fn nil_layer_is_refused_for_edits_and_inspection() {
    let mut s = board_fixture();
    let board = board_id(&s);
    let rule = create(&mut s, definition("Gap", "clearance_nm", json!({}), 200_000));
    let revision = s.revision();
    let bad = definition("Gap", "clearance_nm", json!({"layer":Uuid::nil()}), 200_000);
    for (name, params) in [
        (CREATE, json!({"expected_revision":revision,"definition":bad})),
        (UPDATE, json!({"expected_revision":revision,"rule":rule,"definition":bad})),
    ] {
        let command = crate::command(name).unwrap();
        assert!(matches!(crate::check_params(command, &params), Err(CommandError::InvalidParams(_))), "{name}");
        assert!(matches!(s.execute(name, &params), Err(CommandError::InvalidParams(_))), "{name}");
    }
    let query = json!({"resolve":{"board":board,"layer":Uuid::nil(),"kind":"clearance_nm","mode":"full"}});
    assert!(matches!(s.execute(INSPECT, &query), Err(CommandError::NotFound(_))));
    assert_eq!(s.revision(), revision);
}

#[test]
fn reject_unknown_layers_groups_and_ambiguous_selectors() {
    let mut s = board_fixture();
    edit(&mut s, INITIALIZE_BOARD_SETUP, json!({"copper_layers":2})).unwrap();
    let board = board_id(&s);
    let layer = s.project().unwrap().board_setup().unwrap().copper_stack().next().unwrap().layer;
    let a = class(&mut s, "A");
    let b = class(&mut s, "B");
    let missing = Uuid::from_u128(123);
    let before = s.revision();
    for scope in [
        json!({"layer":missing}),
        json!({"layer":null}),
        json!({"layer_group":"mixed"}),
        json!({"layer_group":missing}),
        json!({"layer_group":null}),
        json!({"layer_group":{"outer":null}}),
        json!({"layer":layer,"layer_group":"outer"}),
        json!({"class_pair":[a,b],"layer":layer}),
        json!({"class_pair":[a,b],"layer_group":"outer"}),
    ] {
        let draft = definition("Invalid", "clearance_nm", scope, 200_000);
        assert!(edit(&mut s, CREATE, json!({"definition":draft})).is_err());
    }
    let query = json!({"resolve":{"board":board,"layer":missing,"kind":"clearance_nm","mode":"full"}});
    assert!(s.execute(INSPECT, &query).is_err());
    assert_eq!(s.revision(), before);
}

#[test]
fn layer_selectors_select_the_layer_vocabulary_above_earlier_formats() {
    let inline = Rule::clone(&project_rule(1));
    let mut net_rule = Rule::clone(&project_rule(2));
    net_rule.scope.nets = Some(vec![Uuid::from_u128(9)]);
    let mut exact = Rule::clone(&project_rule(3));
    exact.scope.layer = Some(Uuid::from_u128(10));
    let mut grouped = Rule::clone(&project_rule(4));
    grouped.scope.layer_group = Some(LayerGroup::Outer);
    let mut net_grouped = Rule::clone(&project_rule(5));
    net_grouped.scope.nets = Some(vec![Uuid::from_u128(9)]);
    net_grouped.scope.layer_group = Some(LayerGroup::Inner);
    let mut borrowing = Rule::clone(&project_rule(6));
    borrowing.scope.layer = Some(Uuid::from_u128(10));
    borrowing.value_nm = None;
    borrowing.rule_set = Some(Uuid::from_u128(7));
    let set = Arc::new(RuleSet { id: Uuid::from_u128(7), revision: 1, name: "Isolation".into(), values: [(Property::ClearanceNm, 300_000)].into() });
    let catalog = |rules: Vec<Rule>, sets: Vec<Arc<RuleSet>>| Catalog { rules: rules.into_iter().map(Arc::new).collect(), sets };
    let round_trip = |catalog: &Catalog| -> String {
        let text = encode(catalog).unwrap();
        let record: Record = serde_json::from_str(&text).unwrap();
        assert_eq!(record.format, catalog.format());
        assert_eq!(record.content_format(), Some(catalog.format()));
        assert_eq!(record.sets.is_some(), matches!(catalog.format(), SET_FORMAT | LAYER_FORMAT), "{text}");
        assert_eq!(&decode(record).unwrap(), catalog);
        text
    };
    let refuse = |text: String| decode(serde_json::from_str(&text).unwrap()).unwrap_err();

    for (rules, sets) in [
        (vec![exact], Vec::new()),
        (vec![grouped.clone()], Vec::new()),
        (vec![inline.clone(), grouped.clone()], Vec::new()),
        (vec![inline.clone(), net_grouped], Vec::new()),
        (vec![grouped], vec![set.clone()]),
        (vec![inline.clone(), borrowing], vec![set.clone()]),
    ] {
        let layered = catalog(rules, sets);
        assert_eq!(content_format(&layered.rules), LAYER_FORMAT);
        assert_eq!(layered.format(), LAYER_FORMAT);
        let text = round_trip(&layered);
        assert!(text.contains(",\"sets\":["), "{text}");
        assert!(refuse(text.replace(LAYER_FORMAT, SET_FORMAT)).contains(LAYER_FORMAT));
        if text.contains(",\"sets\":[]") {
            assert!(!refuse(text.replace(",\"sets\":[]", "")).is_empty());
            for earlier in [NET_FORMAT, FORMAT] {
                let understated = text.replace(LAYER_FORMAT, earlier).replace(",\"sets\":[]", "");
                assert!(refuse(understated).contains(LAYER_FORMAT));
            }
        }
    }

    let unary_text = round_trip(&catalog(vec![inline.clone()], Vec::new()));
    let netted_text = round_trip(&catalog(vec![inline.clone(), net_rule], Vec::new()));
    let set_text = round_trip(&catalog(vec![inline], vec![set]));
    for (text, earlier) in [(unary_text, FORMAT), (netted_text, NET_FORMAT)] {
        let overstated = text.replace(earlier, LAYER_FORMAT).replacen("\n  ]}", "\n  ],\"sets\":[]}", 1);
        assert!(refuse(overstated).contains(LAYER_FORMAT));
    }
    assert!(refuse(set_text.replace(SET_FORMAT, LAYER_FORMAT)).contains(LAYER_FORMAT));

    let mut s = board_fixture();
    edit(&mut s, INITIALIZE_BOARD_SETUP, json!({"copper_layers":2})).unwrap();
    create(&mut s, definition("Base", "clearance_nm", json!({}), 200_000));
    assert_eq!(content_format(s.project().unwrap().design_rules()), FORMAT);
    let earlier = encode_documents(s.snapshot().unwrap()).unwrap();
    let earlier_text = String::from_utf8(earlier[ENTRY_POINT].clone()).unwrap();
    assert!(earlier_text.contains(&format!("\"design_rules\": {{\"format\":\"{FORMAT}\"")), "{earlier_text}");
    assert!(!earlier_text.contains("\"sets\""), "{earlier_text}");
    create(&mut s, definition("Outer", "clearance_nm", json!({"layer_group":"outer"}), 250_000));
    assert_eq!(content_format(s.project().unwrap().design_rules()), LAYER_FORMAT);
    let layered = encode_documents(s.snapshot().unwrap()).unwrap();
    let layered_text = String::from_utf8(layered[ENTRY_POINT].clone()).unwrap();
    assert!(layered_text.contains(&format!("\"design_rules\": {{\"format\":\"{LAYER_FORMAT}\"")), "{layered_text}");
    assert!(layered_text.contains(",\"sets\":[]},\n"), "{layered_text}");
    assert_eq!(decode_documents(&layered).unwrap().design_rules(), s.project().unwrap().design_rules());
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(content_format(s.project().unwrap().design_rules()), FORMAT);
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), earlier);
}
