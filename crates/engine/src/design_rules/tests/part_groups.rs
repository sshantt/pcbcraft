use super::*;
use crate::{
    INITIALIZE_BOARD_SETUP, PLACE_RESISTOR,
    part_groups::{CREATE as CREATE_GROUP, REMOVE as REMOVE_GROUP, SET_GROUPS, UPDATE as UPDATE_GROUP, part_instance_address},
};

fn group(session: &mut Session, name: &str) -> Uuid {
    edit(session, CREATE_GROUP, json!({"name":name})).unwrap();
    session.project().unwrap().part_groups().groups.iter().rev().find(|g| g.name == name).unwrap().id
}

fn with_priority(mut draft: Value, priority: u32) -> Value {
    draft["priority"] = json!(priority);
    draft
}

fn fixture_with_parts(count: usize) -> (Session, Uuid, Vec<String>) {
    let mut s = board_fixture();
    for index in 0..count {
        edit(&mut s, PLACE_RESISTOR, json!({"x_nm": index as i64 * 25_400_000, "y_nm": 0})).unwrap();
    }
    let board = board_id(&s);
    let parts = s.project().unwrap().part_instance_addresses().collect();
    (s, board, parts)
}

#[test]
fn part_group_terms_round_trip_and_select_format_6() {
    let (mut s, board, _) = fixture_with_parts(2);
    let base_before = encode_documents(s.snapshot().unwrap()).unwrap();
    let base_rule = create(&mut s, definition("Base", "clearance_nm", json!({}), 200_000));
    assert_eq!(content_format(s.project().unwrap().design_rules()), FORMAT);
    let earlier = encode_documents(s.snapshot().unwrap()).unwrap();
    let earlier_text = String::from_utf8(earlier[ENTRY_POINT].clone()).unwrap();
    assert!(earlier_text.contains(&format!("\"design_rules\": {{\"format\":\"{FORMAT}\"")), "{earlier_text}");
    assert!(!earlier_text.contains("\"sets\""), "{earlier_text}");

    let g1 = group(&mut s, "Analog");
    let g2 = group(&mut s, "Connectors");
    let (low, high) = (g1.min(g2), g1.max(g2));

    // Unsorted part_groups are canonicalized on create; reordering on update is a no-op.
    let id = create(&mut s, definition("Part groups", "clearance_nm", json!({"boards":[board],"part_groups":[high, low]}), 350_000));
    assert_eq!(content_format(s.project().unwrap().design_rules()), PART_GROUP_FORMAT);
    let listed = inspect(&mut s);
    let saved = listed.as_array().unwrap().iter().find(|r| r["id"] == json!(id)).unwrap();
    assert_eq!(saved["scope"]["part_groups"], json!([low, high]));
    assert_eq!(reopen(&s), rules(&s));

    let rev = s.revision();
    edit(
        &mut s,
        UPDATE,
        json!({"rule":id,"definition":definition("Part groups", "clearance_nm", json!({"boards":[board],"part_groups":[high, low]}), 350_000)}),
    )
    .unwrap();
    assert_eq!(s.revision(), rev);

    // Format /6 is selected and carries the sets array; earlier labels and overstated /6 are refused.
    let docs = encode_documents(s.snapshot().unwrap()).unwrap();
    let text = String::from_utf8(docs[ENTRY_POINT].clone()).unwrap();
    assert!(text.contains(&format!("\"design_rules\": {{\"format\":\"{PART_GROUP_FORMAT}\"")), "{text}");
    assert!(text.contains(",\"sets\":[]},\n"), "{text}");

    let catalog = |rules: Vec<Rule>, sets: Vec<Arc<RuleSet>>| Catalog { rules: rules.into_iter().map(Arc::new).collect(), sets };
    let refuse = |encoded: String| decode(serde_json::from_str(&encoded).unwrap()).unwrap_err();
    let inline = Rule::clone(&project_rule(1));
    let mut pg_rule = Rule::clone(&project_rule(2));
    pg_rule.scope.part_groups = Some(vec![low]);
    let mut term_rule = Rule::clone(&project_rule(3));
    term_rule.scope.object_kinds = Some(vec![ObjectKind::Track]);
    let set = Arc::new(RuleSet {
        id: Uuid::from_u128(10),
        revision: 1,
        name: "Shared".into(),
        values: std::collections::BTreeMap::from([(Property::ClearanceNm, 300_000)]),
    });

    for (rule_list, sets) in [(vec![pg_rule.clone()], Vec::new()), (vec![inline.clone(), term_rule.clone(), pg_rule], vec![set.clone()])] {
        let cat = catalog(rule_list, sets);
        assert_eq!(content_format(&cat.rules), PART_GROUP_FORMAT);
        assert_eq!(cat.format(), PART_GROUP_FORMAT);
        let encoded = encode(&cat).unwrap();
        let record: Record = serde_json::from_str(&encoded).unwrap();
        assert_eq!(record.format, PART_GROUP_FORMAT);
        assert_eq!(record.content_format(), Some(PART_GROUP_FORMAT));
        assert!(record.sets.is_some());
        assert_eq!(&decode(record).unwrap(), &cat);
        for earlier_fmt in [TERM_FORMAT, LAYER_FORMAT, SET_FORMAT] {
            assert!(refuse(encoded.replace(PART_GROUP_FORMAT, earlier_fmt)).contains(PART_GROUP_FORMAT));
        }
        if encoded.contains(",\"sets\":[]") {
            assert!(!refuse(encoded.replace(",\"sets\":[]", "")).is_empty());
            for earlier_fmt in [NET_FORMAT, FORMAT] {
                let understated = encoded.replace(PART_GROUP_FORMAT, earlier_fmt).replace(",\"sets\":[]", "");
                assert!(refuse(understated).contains(PART_GROUP_FORMAT));
            }
        }
    }

    for (cat, actual) in [
        (catalog(vec![inline.clone()], Vec::new()), FORMAT),
        (catalog(vec![inline.clone(), term_rule], Vec::new()), TERM_FORMAT),
        (catalog(vec![inline], vec![set]), SET_FORMAT),
    ] {
        let encoded = encode(&cat).unwrap();
        let overstated = if actual == FORMAT {
            encoded.replace(actual, PART_GROUP_FORMAT).replacen("\n  ]}", "\n  ],\"sets\":[]}", 1)
        } else {
            encoded.replace(actual, PART_GROUP_FORMAT)
        };
        assert!(refuse(overstated).contains(PART_GROUP_FORMAT));
    }

    // Removing the part-group rule downgrades back to /1; removing the base rule omits design_rules.
    edit(&mut s, REMOVE, json!({"rule":id})).unwrap();
    assert_eq!(content_format(s.project().unwrap().design_rules()), FORMAT);
    let after_remove = encode_documents(s.snapshot().unwrap()).unwrap();
    let after_text = String::from_utf8(after_remove[ENTRY_POINT].clone()).unwrap();
    assert!(after_text.contains(&format!("\"design_rules\": {{\"format\":\"{FORMAT}\"")), "{after_text}");
    assert!(!after_text.contains("\"sets\""), "{after_text}");
    edit(&mut s, REMOVE, json!({"rule":base_rule})).unwrap();
    let empty_text = String::from_utf8(encode_documents(s.snapshot().unwrap()).unwrap()[ENTRY_POINT].clone()).unwrap();
    assert!(!empty_text.contains("\"design_rules\""), "{empty_text}");
    assert!(!String::from_utf8(base_before[ENTRY_POINT].clone()).unwrap().contains("\"design_rules\""));
}

#[test]
fn removing_a_referenced_part_group_is_refused_even_with_rebind() {
    let (mut s, board, parts) = fixture_with_parts(2);
    let analog = group(&mut s, "Analog");
    let power = group(&mut s, "Power");
    edit(&mut s, SET_GROUPS, json!({"part_instance":parts[0],"groups":[analog]})).unwrap();

    let board_rule = create(&mut s, definition("Board", "clearance_nm", json!({"boards":[board]}), 200_000));
    let pg_rule = create(&mut s, definition("Analog clearance", "clearance_nm", json!({"part_groups":[analog]}), 400_000));
    assert!(s.project().unwrap().part_group_references(power).is_empty());

    // Preview includes both the membership and the rule that even a rebind cannot move.
    let guarded = s.snapshot().unwrap();
    let params = json!({"expected_revision":s.revision(),"group":analog,"dry_run":true,"rebind":power});
    let preview = s.execute(REMOVE_GROUP, &params).unwrap();
    assert_eq!(preview["references"], json!([{"kind":"part_membership","part_instance":parts[0]},{"kind":"design_rule","rule":pg_rule}]));
    assert!(Arc::ptr_eq(&guarded, &s.snapshot().unwrap()));

    // Plain remove (when empty of members) and rebind (when members exist) are both refused, naming the rule.
    let error = edit(&mut s, REMOVE_GROUP, json!({"group":analog,"rebind":power})).unwrap_err();
    let CommandError::ClassReferenced { references, .. } = &error else { panic!("{error}") };
    assert_eq!(json!(references), json!([{"kind":"design_rule","rule":pg_rule}]));
    let rebind_err = error.to_string();
    assert!(rebind_err.contains(&pg_rule.to_string()), "{rebind_err}");
    assert!(!rebind_err.contains(&board_rule.to_string()), "{rebind_err}");
    assert!(Arc::ptr_eq(&guarded, &s.snapshot().unwrap()));

    // Async prepare_group_rebind also refuses before launching a worker.
    let prep_err = s
        .prepare_group_rebind(&json!({"expected_revision":s.revision(),"group":analog,"rebind":power}))
        .err()
        .expect("prepare_group_rebind must refuse referenced group")
        .to_string();
    assert!(prep_err.contains(&pg_rule.to_string()), "{prep_err}");

    // Clearing memberships still leaves the rule guard active for plain removal.
    edit(&mut s, SET_GROUPS, json!({"part_instance":parts[0],"groups":[]})).unwrap();
    let plain_err = edit(&mut s, REMOVE_GROUP, json!({"group":analog})).unwrap_err().to_string();
    assert!(plain_err.contains(&pg_rule.to_string()), "{plain_err}");

    // Removing the rule frees the group; undoing restores the guard.
    edit(&mut s, REMOVE, json!({"rule":pg_rule})).unwrap();
    s.apply("edit.undo", &Value::Null).unwrap();
    assert!(edit(&mut s, REMOVE_GROUP, json!({"group":analog})).is_err());
    s.apply("edit.redo", &Value::Null).unwrap();
    edit(&mut s, REMOVE_GROUP, json!({"group":analog})).unwrap();
    assert!(s.project().unwrap().part_groups().get(analog).is_none());
}

#[test]
fn part_group_resolution_matches_members_skips_unrelated_and_respects_precedence() {
    let (mut s, board, parts) = fixture_with_parts(3);
    edit(&mut s, INITIALIZE_BOARD_SETUP, json!({"copper_layers":2})).unwrap();
    let analog = group(&mut s, "Analog");
    let connectors = group(&mut s, "Connectors");
    edit(&mut s, SET_GROUPS, json!({"part_instance":parts[0],"groups":[analog]})).unwrap();
    edit(&mut s, SET_GROUPS, json!({"part_instance":parts[1],"groups":[connectors]})).unwrap();
    // parts[2] belongs to no group.

    let proj_rule = create(&mut s, definition("Project", "clearance_nm", json!({}), 100_000));
    let board_rule = create(&mut s, definition("Board", "clearance_nm", json!({"boards":[board]}), 150_000));
    let analog_rule = create(&mut s, definition("Analog", "clearance_nm", json!({"part_groups":[analog]}), 300_000));

    let resolve = |s: &mut Session, part: Option<&str>| {
        let mut q = json!({"board":board,"kind":"clearance_nm","mode":"live"});
        if let Some(p) = part {
            q["part_instance"] = json!(p);
        }
        s.execute(INSPECT, &json!({"resolve":q})).unwrap()
    };

    // Matched component gets the part-group rule at Level::Class, beating Board and Project.
    let matched = resolve(&mut s, Some(&parts[0]));
    assert_eq!(matched["level"], json!("class"));
    assert_eq!(matched["winner"]["id"], json!(analog_rule));
    assert_eq!(matched["winner"]["value_nm"], json!(300_000));

    // Unrelated grouped component and ungrouped component fall back to Board.
    for other in [Some(parts[1].as_str()), Some(parts[2].as_str()), None] {
        let res = resolve(&mut s, other);
        assert_eq!(res["level"], json!("board"));
        assert_eq!(res["winner"]["id"], json!(board_rule));
    }

    // Live membership update immediately changes resolution without editing any rule.
    edit(&mut s, SET_GROUPS, json!({"part_instance":parts[2],"groups":[analog]})).unwrap();
    assert_eq!(resolve(&mut s, Some(&parts[2]))["winner"]["id"], json!(analog_rule));

    // Renaming the group preserves rule matching (UUID identity).
    edit(&mut s, UPDATE_GROUP, json!({"group":analog,"name":"Sensitive Analog"})).unwrap();
    assert_eq!(resolve(&mut s, Some(&parts[0]))["winner"]["id"], json!(analog_rule));

    // Removing the board rule leaves Project as fallback for unrelated components.
    edit(&mut s, REMOVE, json!({"rule":board_rule})).unwrap();
    assert_eq!(resolve(&mut s, Some(&parts[1]))["winner"]["id"], json!(proj_rule));
    assert_eq!(resolve(&mut s, Some(&parts[0]))["winner"]["id"], json!(analog_rule));

    // Read-only session resolves cleanly without mutating.
    let mut reader = Session::with_scope(crate::SessionScope::ReadOnly);
    reader.open_snapshot(s.snapshot().unwrap());
    let rev = reader.revision();
    let ro = resolve(&mut reader, Some(&parts[0]));
    assert_eq!(ro["winner"]["id"], json!(analog_rule));
    assert_eq!(reader.revision(), rev);
}

#[test]
fn part_group_level_ties_and_net_precedence_follow_shared_resolver() {
    let (mut s, net, net_class, _) = from_query::fixture();
    let board = board_id(&s);
    let project = s.project().unwrap();
    let target = crate::nets::ClassTarget::Persistent { project: project.id(), scope: project.net_scope(), net };
    edit(&mut s, crate::nets::SET_CLASSES, json!({"target":target,"classes":[net_class]})).unwrap();

    let g1 = group(&mut s, "Hot");
    let g2 = group(&mut s, "HV");
    let part = s.project().unwrap().part_instance_addresses().next().unwrap();
    edit(&mut s, SET_GROUPS, json!({"part_instance":part,"groups":[g1, g2]})).unwrap();

    // Equal-level (Level::Class) tie between net_class and part_group: tightest min wins.
    let nc_rule = create(&mut s, definition("NC clearance", "clearance_nm", json!({"net_classes":[net_class]}), 250_000));
    let pg_rule = create(&mut s, definition("PG clearance", "clearance_nm", json!({"part_groups":[g1]}), 400_000));
    let res = s.execute(INSPECT, &json!({"resolve":{"board":board,"net":net,"part_instance":part,"kind":"clearance_nm","mode":"full"}})).unwrap();
    assert_eq!(res["level"], json!("class"));
    assert_eq!(res["winner"]["id"], json!(pg_rule));
    let contributors = res["contributors"].as_array().unwrap();
    assert_eq!(contributors.len(), 2);
    assert!(contributors.iter().any(|row| row["id"] == json!(nc_rule)));

    // Equal-level preference disagreement between two part groups yields a conflict and null winner.
    let _p1 = create(&mut s, definition("Pref 1", "preferred_track_width_nm", json!({"part_groups":[g1]}), 200_000));
    let _p2 = create(&mut s, definition("Pref 2", "preferred_track_width_nm", json!({"part_groups":[g2]}), 300_000));
    let pref = s.execute(INSPECT, &json!({"resolve":{"board":board,"part_instance":part,"kind":"preferred_track_width_nm","mode":"full"}})).unwrap();
    assert_eq!(pref["level"], json!("class"));
    assert!(pref["winner"].is_null());
    assert_eq!(pref["conflicts"].as_array().unwrap().len(), 1);

    // Equal-level maximum tie: smallest maximum wins.
    let _max1 = create(&mut s, definition("Max 1", "max_via_diameter_nm", json!({"part_groups":[g1]}), 1_000_000));
    let max2 = create(&mut s, definition("Max 2", "max_via_diameter_nm", json!({"part_groups":[g2]}), 800_000));
    let max_res = s.execute(INSPECT, &json!({"resolve":{"board":board,"part_instance":part,"kind":"max_via_diameter_nm","mode":"full"}})).unwrap();
    assert_eq!(max_res["winner"]["id"], json!(max2));

    // Higher priority at Level::Class beats equal-level rules; Level::Net beats Level::Class regardless of priority.
    let prio_nc = create(&mut s, with_priority(definition("NC prio", "clearance_nm", json!({"net_classes":[net_class]}), 220_000), 5));
    let res = s.execute(INSPECT, &json!({"resolve":{"board":board,"net":net,"part_instance":part,"kind":"clearance_nm","mode":"full"}})).unwrap();
    assert_eq!(res["winner"]["id"], json!(prio_nc));

    let net_rule = create(&mut s, definition("Net clearance", "clearance_nm", json!({"nets":[net]}), 180_000));
    let res = s.execute(INSPECT, &json!({"resolve":{"board":board,"net":net,"part_instance":part,"kind":"clearance_nm","mode":"full"}})).unwrap();
    assert_eq!(res["level"], json!("net"));
    assert_eq!(res["winner"]["id"], json!(net_rule));

    // Combining group and net terms raises specificity only when both are supplied.
    let both = create(&mut s, definition("Net on Hot", "clearance_nm", json!({"nets":[net],"part_groups":[g1]}), 420_000));
    let query = json!({"board":board,"net":net,"part_instance":part,"kind":"clearance_nm","mode":"full"});
    assert_eq!(s.execute(INSPECT, &json!({"resolve":query})).unwrap()["winner"]["id"], json!(both));
    edit(&mut s, SET_GROUPS, json!({"part_instance":part,"groups":[g2]})).unwrap();
    assert_eq!(s.execute(INSPECT, &json!({"resolve":query})).unwrap()["winner"]["id"], json!(net_rule));
}

#[test]
fn invalid_part_group_scopes_and_queries_are_refused() {
    let (mut s, board, _) = fixture_with_parts(1);
    let g = group(&mut s, "Analog");
    let c1 = class(&mut s, "C1");
    let c2 = class(&mut s, "C2");
    let saved = s.snapshot().unwrap();

    for bad_scope in [
        json!({"part_groups":[]}),
        json!({"part_groups":[g, g]}),
        json!({"part_groups":[Uuid::from_u128(99)]}),
        json!({"part_groups":[Uuid::nil()]}),
        json!({"part_groups":null}),
        json!({"class_pair":[c1, c2],"part_groups":[g]}),
    ] {
        let err = edit(&mut s, CREATE, json!({"definition":definition("Bad", "clearance_nm", bad_scope.clone(), 200_000)})).unwrap_err();
        assert!(matches!(err, CommandError::InvalidParams(_)), "{bad_scope}: {err:?}");
        assert!(Arc::ptr_eq(&saved, &s.snapshot().unwrap()));
    }

    // Unknown part_instance returns NotFound; malformed part_instance returns InvalidParams.
    let missing = s
        .execute(INSPECT, &json!({"resolve":{"board":board,"part_instance":part_instance_address(999),"kind":"clearance_nm","mode":"live"}}))
        .unwrap_err();
    assert!(matches!(missing, CommandError::NotFound(_)), "{missing:?}");

    for bad_part in [json!("component-0"), json!("component-01"), json!("R1"), json!(""), json!(null)] {
        let err = s.execute(INSPECT, &json!({"resolve":{"board":board,"part_instance":bad_part,"kind":"clearance_nm","mode":"live"}})).unwrap_err();
        assert!(matches!(err, CommandError::InvalidParams(_)), "{bad_part}: {err:?}");
    }
}

#[test]
fn part_group_rules_work_in_schematic_only_and_survive_template() {
    let mut s = Session::default();
    s.apply("project.new", &json!({"create_board":false})).unwrap();
    let g = group(&mut s, "Connectors");
    let id = create(&mut s, definition("Schematic PG", "clearance_nm", json!({"part_groups":[g]}), 300_000));
    assert_eq!(reopen(&s).iter().map(|r| r.id).collect::<Vec<_>>(), vec![id]);

    let template = s.snapshot().unwrap();
    let copy = crate::persistence::start_from_template(&template, "Copy", &crate::parameters::Parameters::new()).unwrap();
    assert_eq!(copy.design_rules().len(), 1);
    assert_eq!(copy.design_rules()[0].scope.part_groups.as_deref(), Some(&[g][..]));
}
