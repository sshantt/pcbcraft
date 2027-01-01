use super::*;
use crate::persistence::{decode_documents, decode_packed, encode_documents, encode_packed};
use crate::{
    ASSIGN_FOOTPRINT, CONNECT_PINS, DELETE_SYMBOL, INITIALIZE_UPDATE_BASELINE, PLACE_ASSIGNED_FOOTPRINT, PLACE_RESISTOR, SET_FOOTPRINT_TRANSFORM,
};

/// Submit edits through the normal shared command and current revision guard.
fn edit(session: &mut Session, command: &str, mut params: Value) {
    params["expected_revision"] = json!(session.revision());
    session.apply(command, &params).unwrap();
}

/// Begin with real placed packages and an explicitly accepted logical input.
fn initialized() -> Session {
    let mut session = super::super::tests::fixture();
    edit(&mut session, INITIALIZE_UPDATE_BASELINE, json!({}));
    session
}

/// A preview returns review data while leaving authored state and undo untouched.
fn plan(session: &mut Session) -> Value {
    let snapshot = session.snapshot().unwrap();
    let revision = session.revision();
    let before = encode_documents(snapshot.clone()).unwrap();
    let result = session.execute(PREVIEW_UPDATE, &json!({"expected_revision":revision})).unwrap();
    assert_eq!(session.revision(), revision);
    assert!(Arc::ptr_eq(&snapshot, &session.snapshot().unwrap()));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
    result["board_update_preview"].clone()
}

/// Separate, unnamed connections use the same terminal numbers but different components.
fn directive_nets(count: u64) -> (Session, Vec<Uuid>) {
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    let ids = stage_parts(&mut session, count * 2, true);
    let symbols: Vec<_> = session.project().unwrap().symbols().iter().map(|s| s.id()).collect();
    for pair in symbols.as_chunks::<2>().0 {
        edit(&mut session, CONNECT_PINS, json!({"from":{"symbol":pair[0],"terminal":"1"},"to":{"symbol":pair[1],"terminal":"1"}}));
    }
    let terminals = session.project().unwrap().persistent_terminal_nets().unwrap();
    let nets = ids.iter().step_by(2).map(|&id| terminals[&(id, "1".into())]).collect();
    (session, nets)
}

fn directive_fixture() -> (Session, Value) {
    let (mut session, nets) = directive_nets(3);
    edit(&mut session, crate::net_classes::CREATE, json!({"name":"Fast","rules":{}}));
    let p = session.project().unwrap();
    let request = json!({"project":p.id(),"directives":[{"id":Uuid::from_u128(55),"net":nets[0],"entries":[
        {"kind":"class","class":p.net_classes().definitions[0].id},
        {"kind":"rule","property":"clearance_nm","value_nm":250000,"priority":7},
        {"kind":"pair","negative":nets[1],"name":"Link","gap_nm":150000},
        {"kind":"reference","net":nets[2]},
        {"kind":"impedance","target_milliohms":100000}
    ]}]});
    (session, request)
}

#[test]
fn directive_transfer_previews_and_persists_one_scoped_transaction() {
    let (mut s, request) = directive_fixture();
    edit(&mut s, crate::directives::SET, request.clone());
    let before = encode_documents(s.snapshot().unwrap()).unwrap();
    let review = plan(&mut s);
    assert_eq!(review["can_apply"], true, "{review}");
    assert!(review["directives"]["messages"].to_string().contains("100000 mΩ UNRESOLVED"));
    assert!(s.project().unwrap().design_rules().is_empty());
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":review["plan_token"]}));
    let p = s.snapshot().unwrap();
    let pair = &p.differential_pairs()[0];
    assert_eq!(json!(pair.positive), request["directives"][0]["net"]);
    assert_eq!(json!(pair.negative), request["directives"][0]["entries"][2]["negative"]);
    assert_eq!(p.net_registry.record(pair.positive).unwrap().class_bindings[0].class, p.net_classes().definitions[0].id);
    assert!(p.net_registry.record(pair.negative).unwrap().class_bindings.is_empty());
    assert_eq!(p.design_rules()[0].scope.nets, Some(vec![pair.positive]));
    assert_eq!(p.design_rules()[0].scope.boards, Some(vec![p.board_target().unwrap().board]));
    assert_eq!(p.design_rules()[0].value_nm, 250_000);
    let targets = &s.inspect()["project"]["boards"][0]["electrical_targets"];
    assert_eq!(targets["status"], "UNRESOLVED");
    assert_eq!(targets["directives"][0]["entries"][2]["target_milliohms"], 100000);
    let reopened = decode_packed(&encode_packed(p.clone()).unwrap()).unwrap().project;
    assert_eq!(reopened.board.electrical_targets, p.board.electrical_targets);
    assert_eq!(reopened.design_rules(), p.design_rules());
    assert_eq!(reopened.differential_pairs(), p.differential_pairs());
    let again = plan(&mut s);
    assert_eq!(again["directives"]["changed"], false);
    let rev = s.revision();
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":again["plan_token"]}));
    assert_eq!(s.revision(), rev);
    s.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
}

/// Accepted electrical targets save as board/103 and are refused under any earlier header. A removal
/// limit and the pad-override marker stay beside them, byte accounting matches the encoder, and an
/// update that clears the targets returns the board to its earlier format.
#[test]
fn directive_transfer_versions_accepted_targets_in_the_board_format() {
    use crate::persistence::{CURRENT_BOARD_FORMAT, Documents, ENTRY_POINT, document_format, omitted_board_bytes, test_board_path};
    let (mut s, mut request) = directive_fixture();
    // References and impedance create no board objects, so the board holds no applied ownership.
    request["directives"][0]["entries"].as_array_mut().unwrap().retain(|entry| entry["kind"] == "reference" || entry["kind"] == "impedance");
    let earlier = encode_documents(s.snapshot().unwrap()).unwrap();
    let path = test_board_path(&earlier);
    let format = |documents: &Documents, path: &str| document_format(&documents[path]).unwrap();
    assert_eq!(format(&earlier, &path), CURRENT_BOARD_FORMAT);
    edit(&mut s, crate::directives::SET, request.clone());
    let review = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":review["plan_token"]}));

    let saved = encode_documents(s.snapshot().unwrap()).unwrap();
    assert_eq!(format(&saved, &path), "pcbcraft-board/103");
    assert_eq!(format(&saved, ENTRY_POINT), "pcbcraft-project/91");
    let reopened = decode_documents(&saved).unwrap();
    assert!(crate::persistence::has_current_write_formats(&saved, &reopened));
    assert_eq!(encode_documents(reopened).unwrap(), saved);

    let refusal = |change: &dyn Fn(&mut Value)| {
        let mut documents = saved.clone();
        let mut board: Value = serde_json::from_slice(&documents[&path]).unwrap();
        change(&mut board);
        documents.insert(path.clone(), serde_json::to_vec(&board).unwrap());
        decode_documents(&documents).map(drop).unwrap_err()
    };
    let paired = "electrical_targets require board format pcbcraft-board/103 or pcbcraft-board/104, and pcbcraft-board/103 requires them";
    for header in ["pcbcraft-board/102", CURRENT_BOARD_FORMAT] {
        let error = refusal(&|board| board["format"] = json!(header));
        assert!(error.contains(paired), "{header}: {error}");
    }
    let error = refusal(&|board| drop(board.as_object_mut().unwrap().remove("electrical_targets")));
    assert!(error.contains(paired), "{error}");
    let error = refusal(&|board| board["electrical_targets"] = json!([]));
    assert!(error.contains("nonempty list"), "{error}");

    for marker in [false, true] {
        let mut full = crate::Project::clone(s.project().unwrap());
        Arc::make_mut(&mut full.board).pad_override_format = marker;
        let mut stripped = full.clone();
        Arc::make_mut(&mut stripped.board).electrical_targets = Arc::default();
        let omitted = omitted_board_bytes(&full.board, &stripped.board).unwrap();
        let full = encode_documents(Arc::new(full)).unwrap();
        let stripped = encode_documents(Arc::new(stripped)).unwrap();
        assert_eq!(omitted, full[&path].len() - stripped[&path].len(), "marker {marker}");
        let board: Value = serde_json::from_slice(&full[&path]).unwrap();
        assert_eq!(board["pad_override_format"], if marker { json!(true) } else { Value::Null });
        let reopened = decode_documents(&full).unwrap();
        assert_eq!(reopened.board.pad_override_format, marker);
        assert_eq!(encode_documents(reopened).unwrap(), full);
    }

    edit(&mut s, crate::SET_REMOVAL_LIMIT, json!({"limit":11}));
    let limited = encode_documents(s.snapshot().unwrap()).unwrap();
    assert_eq!(format(&limited, &path), "pcbcraft-board/103");
    let reopened = decode_documents(&limited).unwrap();
    assert_eq!(reopened.board.removal_limit, Some(11));
    assert_eq!(encode_documents(reopened).unwrap(), limited);

    edit(&mut s, crate::directives::SET, json!({"project":request["project"],"directives":[]}));
    let review = plan(&mut s);
    assert_eq!(review["can_apply"], true, "{review}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":review["plan_token"]}));
    assert!(s.project().unwrap().board.electrical_targets.is_empty());
    let cleared = encode_documents(s.snapshot().unwrap()).unwrap();
    assert_eq!(format(&cleared, &path), "pcbcraft-board/102");
    edit(&mut s, crate::SET_REMOVAL_LIMIT, json!({"limit":10}));
    let cleared = encode_documents(s.snapshot().unwrap()).unwrap();
    assert_eq!(format(&cleared, &path), format(&earlier, &path));
    assert_eq!(format(&cleared, ENTRY_POINT), format(&earlier, ENTRY_POINT));
}

/// Applied ownership saves as board/104, also when no electrical target was accepted, and is
/// refused under any other header. Byte accounting and the size check cover the record, other
/// newer records stay beside it, and an update that releases it restores the earlier bytes.
#[test]
fn directive_transfer_versions_applied_ownership_in_the_board_format() {
    use crate::persistence::{CURRENT_BOARD_FORMAT, Documents, decode_merge_trial, document_format, omitted_board_bytes, test_board_path};
    for kinds in [&["rule"][..], &["class"], &["pair"], &["class", "rule", "pair", "reference", "impedance"]] {
        let (mut s, mut request) = directive_fixture();
        request["directives"][0]["entries"].as_array_mut().unwrap().retain(|entry| kinds.contains(&entry["kind"].as_str().unwrap()));
        let earlier = encode_documents(s.snapshot().unwrap()).unwrap();
        let path = test_board_path(&earlier);
        let format = |documents: &Documents| document_format(&documents[&path]).unwrap();
        assert_eq!(format(&earlier), CURRENT_BOARD_FORMAT);
        edit(&mut s, crate::directives::SET, request.clone());
        let review = plan(&mut s);
        edit(&mut s, APPLY_UPDATE, json!({"plan_token":review["plan_token"]}));

        let project = s.snapshot().unwrap();
        assert!(!project.board.applied_directives.is_empty(), "{kinds:?}");
        assert_eq!(project.board.electrical_targets.is_empty(), !kinds.contains(&"pair"), "{kinds:?}");
        let saved = encode_documents(project.clone()).unwrap();
        assert_eq!(format(&saved), "pcbcraft-board/104", "{kinds:?}");
        let reopened = decode_documents(&saved).unwrap();
        assert!(crate::persistence::has_current_write_formats(&saved, &reopened));
        assert_eq!(reopened.board.applied_directives, project.board.applied_directives);
        assert_eq!(encode_documents(reopened).unwrap(), saved);

        let changed = |change: &dyn Fn(&mut Value)| {
            let mut documents = saved.clone();
            let mut board: Value = serde_json::from_slice(&documents[&path]).unwrap();
            change(&mut board);
            documents.insert(path.clone(), serde_json::to_vec(&board).unwrap());
            documents
        };
        let paired = "applied_directives and pcbcraft-board/104 require each other";
        for header in ["pcbcraft-board/103", "pcbcraft-board/102", CURRENT_BOARD_FORMAT] {
            let relabelled = changed(&|board| board["format"] = json!(header));
            for error in [decode_documents(&relabelled).unwrap_err(), decode_merge_trial(&relabelled).unwrap_err()] {
                assert!(error.contains(paired), "{kinds:?} {header}: {error}");
            }
        }
        // Only a merge's trial reader opens format 104 while the merge holds the record back.
        let held_back = changed(&|board| drop(board.as_object_mut().unwrap().remove("applied_directives")));
        let error = decode_documents(&held_back).unwrap_err();
        assert!(error.contains(paired), "{kinds:?}: {error}");
        assert!(decode_merge_trial(&held_back).unwrap().board.applied_directives.is_empty());
        let error = decode_documents(&changed(&|board| board["applied_directives"] = json!({}))).unwrap_err();
        assert!(error.contains("nonempty record"), "{kinds:?}: {error}");

        for marker in [false, true] {
            let mut full = crate::Project::clone(&project);
            Arc::make_mut(&mut full.board).pad_override_format = marker;
            let mut stripped = full.clone();
            let board = Arc::make_mut(&mut stripped.board);
            board.applied_directives = Arc::default();
            board.electrical_targets = Arc::default();
            let omitted = omitted_board_bytes(&full.board, &stripped.board).unwrap();
            let full = encode_documents(Arc::new(full)).unwrap();
            let stripped = encode_documents(Arc::new(stripped)).unwrap();
            assert_eq!(omitted, full[&path].len() - stripped[&path].len(), "{kinds:?} marker {marker}");
            let reopened = decode_documents(&full).unwrap();
            assert_eq!(reopened.board.pad_override_format, marker);
            assert_eq!(encode_documents(reopened).unwrap(), full);
        }
        let mut bare = crate::Project::clone(&project);
        bare.board = Arc::default();
        assert!(!Session::needs_board_size_check(None, &bare));
        Arc::make_mut(&mut bare.board).applied_directives = project.board.applied_directives.clone();
        assert!(Session::needs_board_size_check(None, &bare));

        edit(&mut s, crate::SET_REMOVAL_LIMIT, json!({"limit":11}));
        let limited = encode_documents(s.snapshot().unwrap()).unwrap();
        assert_eq!(format(&limited), "pcbcraft-board/104");
        assert_eq!(encode_documents(decode_documents(&limited).unwrap()).unwrap(), limited);
        edit(&mut s, crate::SET_REMOVAL_LIMIT, json!({"limit":10}));

        edit(&mut s, crate::directives::SET, json!({"project":request["project"],"directives":[]}));
        let review = plan(&mut s);
        assert_eq!(review["can_apply"], true, "{review}");
        edit(&mut s, APPLY_UPDATE, json!({"plan_token":review["plan_token"]}));
        let released = s.snapshot().unwrap();
        assert!(released.board.applied_directives.is_empty() && released.board.electrical_targets.is_empty());
        assert_eq!(format(&encode_documents(released).unwrap()), format(&earlier));
    }
}

#[test]
fn directive_transfer_defers_for_partial_apply_and_reports_missing_terminals() {
    let (mut s, mut request) = directive_fixture();
    edit(&mut s, crate::directives::SET, request.clone());
    let review = plan(&mut s);
    let exclude = &review["change_choices"][0]["id"];
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":review["plan_token"],"exclude_changes":[exclude]}));
    assert!(s.project().unwrap().design_rules().is_empty());
    assert!(s.project().unwrap().differential_pairs().is_empty());
    edit(&mut s, crate::net_labels::ADD, json!({"name":"Isolated","style":"local","x_nm":0,"y_nm":0}));
    let p = s.project().unwrap();
    let label = p.net_labels()[0].id;
    let id = p.net_registry.records.iter().find(|r| r.primary.object == label).unwrap().id;
    request["directives"][0]["entries"][3]["net"] = json!(id);
    edit(&mut s, crate::directives::SET, request);
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false);
    assert!(blocked["directives"]["conflicts"].to_string().contains("no proposed board terminals"));
}

#[test]
fn directive_transfer_only_update_rejects_stale_or_conflicting_review() {
    let (mut s, mut request) = directive_fixture();
    let initial = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":initial["plan_token"]}));
    edit(&mut s, crate::directives::SET, request.clone());
    let stale = plan(&mut s);
    request["directives"][0]["entries"][1]["value_nm"] = json!(260000);
    edit(&mut s, crate::directives::SET, request.clone());
    assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":stale["plan_token"],"expected_revision":s.revision()})).is_err());
    let current = plan(&mut s);
    assert_eq!(current["directives"]["changed"], true);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":current["plan_token"]}));
    let created_rule = s.project().unwrap().design_rules()[0].clone();
    // Editing an unmodified directive-owned rule propagates in place on Update PCB.
    request["directives"][0]["entries"][1]["value_nm"] = json!(270000);
    edit(&mut s, crate::directives::SET, request.clone());
    let updated = plan(&mut s);
    assert_eq!(updated["can_apply"], true, "{updated}");
    assert_eq!(updated["directives"]["changed"], true);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":updated["plan_token"]}));
    assert_eq!(s.project().unwrap().design_rules()[0].id, created_rule.id);
    assert_eq!(s.project().unwrap().design_rules()[0].revision, 2);
    assert_eq!(s.project().unwrap().design_rules()[0].value_nm, 270_000);
    // Once a rule is manually edited on the board, a conflicting directive edit must block Apply.
    let manual = json!({"name":"Manual override","kind":"clearance_nm","scope":created_rule.scope,"value_nm":260_000,"priority":7,
        "enabled":{"live":true,"full":true}});
    edit(&mut s, crate::design_rules::UPDATE, json!({"rule":created_rule.id,"definition":manual}));
    request["directives"][0]["entries"][1]["value_nm"] = json!(280000);
    edit(&mut s, crate::directives::SET, request);
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false);
    assert!(blocked["directives"]["conflicts"].to_string().contains("260000"));
    let before = s.snapshot().unwrap();
    assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":s.revision()})).is_err());
    assert!(Arc::ptr_eq(&before, &s.snapshot().unwrap()));
}

/// An unchanged managed rule is not a shortcut past a newly authored board conflict.
#[test]
fn directive_conflict_rechecks_kept_rules_after_reopen_and_rejects_stale_authority() {
    let (mut s, request) = directive_fixture();
    edit(&mut s, crate::directives::SET, request.clone());
    let first = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":first["plan_token"]}));
    let stale = plan(&mut s);
    let managed = s.project().unwrap().design_rules()[0].clone();
    let definition = json!({"name":"Board clearance","kind":"clearance_nm","scope":managed.scope,"value_nm":200_000,
        "priority":7,"enabled":{"live":true,"full":true}});
    edit(&mut s, crate::design_rules::CREATE, json!({"definition":definition}));
    let manual = s.project().unwrap().design_rules().iter().find(|r| r.id != managed.id).unwrap().id;
    assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":stale["plan_token"],"expected_revision":s.revision()})).is_err());
    let saved = encode_documents(s.snapshot().unwrap()).unwrap();
    s.open_snapshot(decode_documents(&saved).unwrap());
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false, "{blocked}");
    assert_eq!(blocked["directives"]["changed"], false);
    let conflict = blocked["directives"]["conflicts"][0].as_str().unwrap();
    for expected in [request["directives"][0]["id"].as_str().unwrap(), &manual.to_string(), "clearance_nm", "250000", "200000", "priority 7"] {
        assert!(conflict.contains(expected), "{conflict}");
    }
    assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":s.revision()})).is_err());
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), saved);
    edit(&mut s, crate::design_rules::REMOVE, json!({"rule":manual}));
    assert_eq!(plan(&mut s)["directives"]["conflicts"], json!([]));
    s.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(plan(&mut s)["directives"]["conflicts"], blocked["directives"]["conflicts"]);
}

/// The class part of a net selector sees the final draft, not just memberships already staged
/// when the rule entry was visited. A different net and a nonmember do not match.
#[test]
fn directive_conflict_uses_final_memberships_and_matching_net_identity() {
    let (mut s, mut request) = directive_fixture();
    let directive = &request["directives"][0];
    let net = directive["net"].clone();
    let class = directive["entries"][0]["class"].clone();
    let other = directive["entries"][2]["negative"].clone();
    let rule = directive["entries"][1].clone();
    let definition = json!({"name":"Conditional","kind":"clearance_nm","scope":{"nets":[net],"net_classes":[class]},
        "value_nm":250_000,"priority":7,"enabled":{"live":true,"full":false}});
    edit(&mut s, crate::design_rules::CREATE, json!({"definition":definition}));
    request["directives"][0]["entries"] = json!([rule]);
    request["directives"].as_array_mut().unwrap().push(json!({"id":Uuid::from_u128(56),"net":other,"entries":[{"kind":"class","class":class}]}));
    edit(&mut s, crate::directives::SET, request.clone());
    let allowed = plan(&mut s);
    assert_eq!(allowed["can_apply"], true, "{allowed}");
    request["directives"][1]["net"] = net;
    edit(&mut s, crate::directives::SET, request);
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false, "{blocked}");
    assert!(blocked["directives"]["conflicts"][0].as_str().unwrap().contains("live=true, full=false"));
    assert_eq!(s.project().unwrap().design_rules().len(), 1);
    assert!(s.project().unwrap().board.applied_directives.is_empty());
}

/// Only the winning rule in each mode matters. A tighter bound is visible but compatible;
/// a weaker bound or changed preference must be reconciled before the transaction can commit.
#[test]
fn directive_conflict_compares_effective_board_priority_by_mode() {
    for (property, board_value, live, blocked) in [
        ("clearance_nm", 200_000, true, true),
        ("clearance_nm", 300_000, false, false),
        ("max_via_diameter_nm", 300_000, false, true),
        ("max_via_diameter_nm", 200_000, true, false),
        ("preferred_track_width_nm", 300_000, true, true),
    ] {
        let (mut s, nets) = directive_nets(1);
        let net = nets[0];
        let project = s.project().unwrap().id();
        let board = s.project().unwrap().board_target().unwrap().board;
        let definition = json!({"name":"Board override","kind":property,"scope":{"nets":[net],"boards":[board]},
            "value_nm":board_value,"priority":8,"enabled":{"live":live,"full":!live}});
        edit(&mut s, crate::design_rules::CREATE, json!({"definition":definition}));
        let manual = s.project().unwrap().design_rules()[0].clone();
        let entry = json!({"kind":"rule","property":property,"value_nm":250_000,"priority":7});
        edit(&mut s, crate::directives::SET, json!({"project":project,"directives":[{"id":Uuid::from_u128(5),"net":net,"entries":[entry]}]}));
        let review = plan(&mut s);
        assert_eq!(review["can_apply"], !blocked, "{review}");
        let rows = &review["directives"][if blocked { "conflicts" } else { "messages" }];
        let mode = if live { "Live" } else { "Full" };
        assert!(rows.to_string().contains(&format!("overridden in {mode} by rule {}", manual.id)), "{review}");
        if blocked {
            assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":review["plan_token"],"expected_revision":s.revision()})).is_err());
            assert_eq!(s.project().unwrap().design_rules().len(), 1);
        } else {
            edit(&mut s, APPLY_UPDATE, json!({"plan_token":review["plan_token"]}));
            let p = s.project().unwrap();
            for (mode, enabled) in [(crate::design_rules::Mode::Live, live), (crate::design_rules::Mode::Full, !live)] {
                let resolved = p.resolve_design_rule(board, Some(net), manual.kind, mode).unwrap();
                assert_eq!(resolved.value_nm, Some(if enabled { board_value } else { 250_000 }));
            }
        }
        assert!(s.project().unwrap().design_rules().contains(&manual));
    }
}

#[test]
fn directive_edit_propagates_rules_classes_pairs_and_targets_across_save_and_undo() {
    let (mut s, mut request) = directive_fixture();
    edit(&mut s, crate::net_classes::CREATE, json!({"name":"HighSpeed","rules":{}}));
    let class_by_name = |name: &str| s.project().unwrap().net_classes().definitions.iter().find(|c| c.name == name).unwrap().id;
    let class1 = class_by_name("Fast");
    let class2 = class_by_name("HighSpeed");
    let net0: Uuid = serde_json::from_value(request["directives"][0]["net"].clone()).unwrap();
    let net2: Uuid = serde_json::from_value(request["directives"][0]["entries"][2]["negative"].clone()).unwrap();
    let net4: Uuid = serde_json::from_value(request["directives"][0]["entries"][3]["net"].clone()).unwrap();

    edit(&mut s, crate::directives::SET, request.clone());
    let first = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":first["plan_token"]}));
    let after_first = s.snapshot().unwrap();
    let rule_id = after_first.design_rules()[0].id;
    let pair_id = after_first.differential_pairs()[0].id;
    assert_eq!(after_first.board.applied_directives.rules.len(), 1);
    assert_eq!(after_first.board.applied_directives.classes.len(), 1);
    assert_eq!(after_first.board.applied_directives.pairs.len(), 1);
    assert_eq!(s.inspect()["project"]["boards"][0]["applied_directives"]["rules"][0]["rule"], json!(rule_id));

    // Edit every entry kind on the same directive: value/priority + new rule, class replacement,
    // pair rename + negative retarget + gap, reference net and impedance target.
    request["directives"][0]["entries"] = json!([
        {"kind":"class","class":class2},
        {"kind":"rule","property":"clearance_nm","value_nm":300000,"priority":9},
        {"kind":"rule","property":"min_track_width_nm","value_nm":180000,"priority":4},
        {"kind":"pair","negative":net4,"name":"DiffA","gap_nm":175000},
        {"kind":"reference","net":net2},
        {"kind":"impedance","target_milliohms":90000}
    ]);
    edit(&mut s, crate::directives::SET, request);
    assert_eq!(s.inspect()["project"]["directives_needing_review"], json!([]));
    let before_edit_apply = encode_documents(s.snapshot().unwrap()).unwrap();
    let review = plan(&mut s);
    assert_eq!(review["can_apply"], true, "{review}");
    assert_eq!(review["directives"]["changed"], true);
    let msgs = review["directives"]["messages"].to_string();
    assert!(msgs.contains("update rule") && msgs.contains("remove class") && msgs.contains("assign class") && msgs.contains("Update pair"), "{msgs}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":review["plan_token"]}));

    let p = s.snapshot().unwrap();
    assert_eq!(p.design_rules().len(), 2);
    let clearance = p.design_rules().iter().find(|r| r.kind == crate::net_classes::Property::ClearanceNm).unwrap();
    assert_eq!(clearance.id, rule_id);
    assert_eq!(clearance.revision, 2);
    assert_eq!(clearance.value_nm, 300_000);
    assert_eq!(clearance.priority, 9);
    let width = p.design_rules().iter().find(|r| r.kind == crate::net_classes::Property::MinTrackWidthNm).unwrap();
    assert_eq!(width.value_nm, 180_000);
    assert_eq!(width.priority, 4);
    let bindings = &p.net_registry.record(net0).unwrap().class_bindings;
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].class, class2);
    assert_ne!(bindings[0].class, class1);
    assert_eq!(p.differential_pairs().len(), 1);
    let pair = &p.differential_pairs()[0];
    assert_eq!(pair.id, pair_id);
    assert_eq!(pair.positive, net0);
    assert_eq!(pair.negative, net4);
    assert_eq!(pair.name, "DiffA");
    assert_eq!(p.board.electrical_targets[0].entries.len(), 3);
    let inspected_targets = &s.inspect()["project"]["boards"][0]["electrical_targets"];
    assert_eq!(inspected_targets["directives"][0]["entries"][0]["gap_nm"], 175_000);
    assert_eq!(inspected_targets["directives"][0]["entries"][1]["net"], json!(net2));
    assert_eq!(inspected_targets["directives"][0]["entries"][2]["target_milliohms"], 90_000);

    // Re-preview is a no-op, save/reopen preserves everything identically, and undo/redo restores exact bytes.
    let noop = plan(&mut s);
    assert_eq!(noop["directives"]["changed"], false);
    let docs = encode_documents(p.clone()).unwrap();
    let reopened = decode_documents(&docs).unwrap();
    assert_eq!(reopened.design_rules(), p.design_rules());
    assert_eq!(reopened.differential_pairs(), p.differential_pairs());
    assert_eq!(reopened.board.electrical_targets, p.board.electrical_targets);
    assert_eq!(reopened.board.applied_directives, p.board.applied_directives);
    assert_eq!(decode_packed(&encode_packed(p.clone()).unwrap()).unwrap().project.board.applied_directives, p.board.applied_directives);
    s.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before_edit_apply);
    s.apply("edit.redo", &Value::Null).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), docs);
}

#[test]
fn directive_delete_propagates_and_preserves_manual_rules_classes_and_pairs() {
    let (mut s, mut request) = directive_fixture();
    edit(&mut s, crate::net_classes::CREATE, json!({"name":"ManualClass","rules":{}}));
    let class_by_name = |name: &str| s.project().unwrap().net_classes().definitions.iter().find(|c| c.name == name).unwrap().id;
    let class_dir = class_by_name("Fast");
    let class_manual = class_by_name("ManualClass");
    let net0: Uuid = serde_json::from_value(request["directives"][0]["net"].clone()).unwrap();
    let net2: Uuid = serde_json::from_value(request["directives"][0]["entries"][2]["negative"].clone()).unwrap();
    let net4: Uuid = serde_json::from_value(request["directives"][0]["entries"][3]["net"].clone()).unwrap();
    let project_id = s.project().unwrap().id();
    let board_id = s.project().unwrap().board_target().unwrap().board;

    // Add a second directive on net4 whose rule will later be manually modified on the board.
    let d2_id = Uuid::from_u128(56);
    request["directives"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":d2_id,"net":net4,"entries":[{"kind":"rule","property":"min_track_width_nm","value_nm":200000,"priority":3}]}));
    edit(&mut s, crate::directives::SET, request.clone());
    let initial = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":initial["plan_token"]}));

    // Add manual board rule and manual class binding on net0.
    let manual_rule = json!({"name":"Manual clearance","kind":"clearance_nm","scope":{"boards":[board_id],"nets":[net2]},"value_nm":320_000,"priority":1,
        "enabled":{"live":true,"full":true}});
    edit(&mut s, crate::design_rules::CREATE, json!({"definition":manual_rule}));
    let target = json!({"kind":"persistent","project":project_id,"scope":s.project().unwrap().net_scope(),"net":net0});
    edit(&mut s, crate::nets::SET_CLASSES, json!({"target":target,"classes":[class_dir, class_manual]}));
    let d2_rule_id = s.project().unwrap().design_rules().iter().find(|r| r.kind == crate::net_classes::Property::MinTrackWidthNm).unwrap().id;

    // Step 1: Delete ONLY the rule and pair entries from D1 (partial entry deletion).
    request["directives"][0]["entries"] = json!([
        {"kind":"class","class":class_dir},
        {"kind":"reference","net":net4},
        {"kind":"impedance","target_milliohms":100000}
    ]);
    edit(&mut s, crate::directives::SET, request);
    let partial_del = plan(&mut s);
    assert_eq!(partial_del["can_apply"], true, "{partial_del}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":partial_del["plan_token"]}));
    assert!(s.project().unwrap().differential_pairs().is_empty());
    assert_eq!(s.project().unwrap().design_rules().len(), 2); // manual_rule + d2_rule
    assert_eq!(s.project().unwrap().net_registry.record(net0).unwrap().class_bindings.len(), 2);

    // Manually modify D2's board rule and create a manual pair now that net0/net2 are free,
    // so full directive deletion must preserve both the manual pair and manually-modified rule.
    let d2_edited = json!({"name":"Board owned width","kind":"min_track_width_nm","scope":{"boards":[board_id],"nets":[net4]},"value_nm":220_000,"priority":3,
        "enabled":{"live":true,"full":true}});
    edit(&mut s, crate::design_rules::UPDATE, json!({"rule":d2_rule_id,"definition":d2_edited}));
    let manual_pair = crate::nets::new_pair_id().unwrap();
    edit(&mut s, crate::nets::CREATE_PAIR, json!({"pair":manual_pair,"positive":net0,"negative":net2,"name":"ManualPair"}));

    // Step 2: Delete ALL directives. First verify a partial physical update defers directive deletion.
    edit(&mut s, crate::directives::SET, json!({"project":project_id,"directives":[]}));
    edit(&mut s, PLACE_RESISTOR, json!({"x_nm":20_000_000,"y_nm":20_000_000}));
    let deferred = plan(&mut s);
    assert_eq!(deferred["directives"]["deferred"], true);
    assert_eq!(s.project().unwrap().board.applied_directives.classes.len(), 1);
    s.apply("edit.undo", &Value::Null).unwrap(); // undo extra unmapped resistor

    // Now run complete update: D1's class and targets are removed, applied_directives empties,
    // while manual_rule, manual_pair, class_manual on net0, and manually-edited d2_rule all survive!
    let before_delete_apply = encode_documents(s.snapshot().unwrap()).unwrap();
    let full_del = plan(&mut s);
    assert_eq!(full_del["can_apply"], true, "{full_del}");
    assert_eq!(full_del["directives"]["changed"], true);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":full_del["plan_token"]}));

    let p = s.snapshot().unwrap();
    assert_eq!(p.design_rules().len(), 2);
    assert!(p.design_rules().iter().any(|r| r.id == d2_rule_id && r.value_nm == 220_000));
    assert!(p.design_rules().iter().any(|r| r.name == "Manual clearance"));
    let bindings = &p.net_registry.record(net0).unwrap().class_bindings;
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].class, class_manual);
    assert_eq!(p.differential_pairs().len(), 1);
    assert_eq!(p.differential_pairs()[0].id, manual_pair);
    assert!(p.board.electrical_targets.is_empty());
    assert!(p.board.applied_directives.is_empty());
    assert!(s.inspect()["project"]["boards"][0].get("electrical_targets").is_none());
    assert!(s.inspect()["project"]["boards"][0].get("applied_directives").is_none());

    // Board JSON omits empty applied_directives, re-preview is a pure no-op, and undo restores pre-delete state.
    let docs = encode_documents(p.clone()).unwrap();
    let board_path = docs.keys().find(|k| k.ends_with("board.json")).unwrap();
    let board_text = std::str::from_utf8(&docs[board_path]).unwrap();
    assert!(!board_text.contains("applied_directives") && !board_text.contains("electrical_targets"));
    let again = plan(&mut s);
    assert!(again.get("directives").is_none());
    s.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before_delete_apply);
}

#[test]
fn directive_shared_classes_net_retarget_retired_delete_and_malformed_applied_records() {
    let (mut s, mut request) = directive_fixture();
    let project_id = s.project().unwrap().id();
    let class1 = s.project().unwrap().net_classes().definitions[0].id;
    let net0: Uuid = serde_json::from_value(request["directives"][0]["net"].clone()).unwrap();
    let net2: Uuid = serde_json::from_value(request["directives"][0]["entries"][2]["negative"].clone()).unwrap();
    let net4: Uuid = serde_json::from_value(request["directives"][0]["entries"][3]["net"].clone()).unwrap();
    let d1_id = Uuid::from_u128(55);
    let d2_id = Uuid::from_u128(56);

    // Two directives share (net0, class1); deleting D1 must keep class1 on net0 until D2 is also deleted.
    request["directives"] = json!([
        {"id":d1_id,"net":net0,"entries":[{"kind":"class","class":class1},{"kind":"rule","property":"clearance_nm","value_nm":250000,"priority":5}]},
        {"id":d2_id,"net":net0,"entries":[{"kind":"class","class":class1},{"kind":"pair","negative":net2,"name":"SharedPair","gap_nm":150000}]}
    ]);
    edit(&mut s, crate::directives::SET, request);
    let r1 = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":r1["plan_token"]}));
    assert_eq!(s.project().unwrap().net_registry.record(net0).unwrap().class_bindings.len(), 1);
    assert_eq!(s.project().unwrap().board.applied_directives.classes.len(), 2);

    // Retarget D1 from net0 to net4: rule moves from net0 to net4 with no leak onto net0; class1 stays on net0 for D2 and is added on net4.
    let orig_rule = s.project().unwrap().design_rules()[0].id;
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_id,"directives":[
            {"id":d1_id,"net":net4,"entries":[{"kind":"class","class":class1},{"kind":"rule","property":"clearance_nm","value_nm":250000,"priority":5}]},
            {"id":d2_id,"net":net0,"entries":[{"kind":"class","class":class1},{"kind":"pair","negative":net2,"name":"SharedPair","gap_nm":150000}]}
        ]}),
    );
    let r2 = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":r2["plan_token"]}));
    let p2 = s.snapshot().unwrap();
    assert_eq!(p2.design_rules().len(), 1);
    assert_eq!(p2.design_rules()[0].id, orig_rule);
    assert_eq!(p2.design_rules()[0].scope.nets, Some(vec![net4]));
    assert_eq!(p2.net_registry.record(net0).unwrap().class_bindings.len(), 1);
    assert_eq!(p2.net_registry.record(net4).unwrap().class_bindings.len(), 1);

    // Test backward-compatible reopen of a format 103 board.json, which has no applied_directives,
    // and refusal of malformed applied_directives records.
    let mut docs = encode_documents(p2.clone()).unwrap();
    let board_path = docs.keys().find(|k| k.ends_with("board.json")).cloned().unwrap();
    let stored: Value = serde_json::from_slice(&docs[&board_path]).unwrap();
    let mut legacy = stored.clone();
    legacy.as_object_mut().unwrap().remove("applied_directives");
    legacy["format"] = json!("pcbcraft-board/103");
    docs.insert(board_path.clone(), serde_json::to_vec(&legacy).unwrap());
    let legacy_reopened = decode_documents(&docs).unwrap();
    assert!(legacy_reopened.board.applied_directives.is_empty());
    let orig_pair = p2.differential_pairs()[0].id;
    let orig_rule_rev = p2.design_rules()[0].revision;
    for bad_applied in [
        Value::Null,
        json!({}),
        json!({"rules":[]}),
        json!({"classes":[]}),
        json!({"pairs":[]}),
        json!({"unknown":true}),
        json!({"rules":[{"directive":Uuid::nil(),"property":"clearance_nm","rule":orig_rule,"net":net4,"value_nm":250000,"priority":5,"revision":orig_rule_rev}]}),
        json!({"rules":[{"directive":d1_id,"property":"clearance_nm","rule":Uuid::from_u128(999999),"net":net4,"value_nm":250000,"priority":5,"revision":orig_rule_rev}]}),
        json!({"rules":[{"directive":d1_id,"property":"clearance_nm","rule":orig_rule,"net":net4,"value_nm":260000,"priority":5,"revision":orig_rule_rev}]}),
        json!({"classes":[{"directive":d1_id,"net":Uuid::from_u128(999999),"class":class1}]}),
        json!({"pairs":[{"directive":d2_id,"pair":Uuid::from_u128(999999),"positive":net0,"negative":net2,"name":"SharedPair"}]}),
        json!({"pairs":[{"directive":d2_id,"pair":orig_pair,"positive":net0,"negative":net2,"name":"WrongPair"}]}),
    ] {
        let mut bad = stored.clone();
        bad["applied_directives"] = bad_applied;
        docs.insert(board_path.clone(), serde_json::to_vec(&bad).unwrap());
        assert!(decode_documents(&docs).is_err());
    }

    // Delete the wire of net2 (retiring net2 and flagging D2's pair NeedsReview), then delete both directives
    // and run Update PCB: all directive-owned rules, classes and NeedsReview pairs are cleanly removed.
    let wire_id = s.project().unwrap().wires()[1].id();
    edit(&mut s, crate::DELETE_WIRE, json!({"wire":wire_id}));
    assert!(matches!(s.project().unwrap().differential_pairs()[0].state, crate::nets::PairState::NeedsReview { .. }));
    edit(&mut s, crate::directives::SET, json!({"project":project_id,"directives":[]}));
    let r3 = plan(&mut s);
    assert_eq!(r3["can_apply"], true, "{r3}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":r3["plan_token"]}));
    let p3 = s.snapshot().unwrap();
    assert!(p3.design_rules().is_empty());
    assert!(p3.differential_pairs().is_empty());
    assert!(p3.net_registry.record(net0).unwrap().class_bindings.is_empty());
    assert!(p3.net_registry.record(net4).unwrap().class_bindings.is_empty());
    assert!(p3.board.applied_directives.is_empty());
}

/// F1: Inherited directive class bindings across split and merge reconcile by `(origin, class)`
/// on deletion and retargeting without dropping unrelated origins or manual bindings.
#[test]
fn directive_class_reconciles_across_split_and_merge_on_delete_and_retarget() {
    let mut s = Session::default();
    s.apply("project.new", &json!({"create_board":true})).unwrap();
    let ids = stage_parts(&mut s, 8, true);
    let symbols: Vec<_> = s.project().unwrap().symbols().iter().map(|sym| sym.id()).collect();
    // Build net A across symbols 0-1-2-3 (middle wire 1-2 will be deleted to split A -> A, B),
    // net C across symbols 4-5, and net D across symbols 6-7.
    edit(&mut s, CONNECT_PINS, json!({"from":{"symbol":symbols[0],"terminal":"1"},"to":{"symbol":symbols[1],"terminal":"1"}}));
    edit(&mut s, CONNECT_PINS, json!({"from":{"symbol":symbols[1],"terminal":"1"},"to":{"symbol":symbols[2],"terminal":"1"}}));
    let split_wire = s.project().unwrap().wires().last().unwrap().id();
    edit(&mut s, CONNECT_PINS, json!({"from":{"symbol":symbols[2],"terminal":"1"},"to":{"symbol":symbols[3],"terminal":"1"}}));
    edit(&mut s, CONNECT_PINS, json!({"from":{"symbol":symbols[4],"terminal":"1"},"to":{"symbol":symbols[5],"terminal":"1"}}));
    edit(&mut s, CONNECT_PINS, json!({"from":{"symbol":symbols[6],"terminal":"1"},"to":{"symbol":symbols[7],"terminal":"1"}}));
    edit(&mut s, crate::net_classes::CREATE, json!({"name":"Fast","rules":{}}));
    edit(&mut s, crate::net_classes::CREATE, json!({"name":"Manual","rules":{}}));
    let class_by_name = |s: &Session, name: &str| s.project().unwrap().net_classes().definitions.iter().find(|c| c.name == name).unwrap().id;
    let fast = class_by_name(&s, "Fast");
    let manual = class_by_name(&s, "Manual");
    let project_id = s.project().unwrap().id();
    let net_of = |s: &Session, part_idx: usize| s.project().unwrap().persistent_terminal_nets().unwrap()[&(ids[part_idx], "1".into())];
    let net_a = net_of(&s, 0);
    let net_c = net_of(&s, 4);
    let net_d = net_of(&s, 6);
    let dir_id = Uuid::from_u128(701);

    // Apply directive assigning Fast to net A.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_id,"directives":[{"id":dir_id,"net":net_a,"entries":[{"kind":"class","class":fast}]}]}),
    );
    let r0 = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":r0["plan_token"]}));

    // A catalog rebind is manual even when it collapses into an identical managed binding.
    let before_split = s.snapshot().unwrap();
    let scope = s.project().unwrap().net_scope();
    let target = |net: Uuid| json!({"kind":"persistent","project":project_id,"scope":scope,"net":net});
    edit(&mut s, crate::nets::SET_CLASSES, json!({"target":target(net_a),"classes":[fast,manual]}));
    edit(&mut s, crate::DELETE_WIRE, json!({"wire":split_wire}));
    let branch = net_of(&s, 2);
    let both_classes = s.snapshot().unwrap();
    for (protected, managed, deduplicate) in [(branch, net_a, false), (branch, net_a, true), (net_a, branch, true)] {
        s.open_snapshot(both_classes.clone());
        edit(&mut s, crate::nets::SET_CLASSES, json!({"target":target(managed),"classes":[fast]}));
        if !deduplicate {
            edit(&mut s, crate::nets::SET_CLASSES, json!({"target":target(protected),"classes":[manual]}));
        }
        edit(&mut s, crate::net_classes::REMOVE, json!({"class":manual,"rebind":fast}));
        let saved = encode_documents(s.snapshot().unwrap()).unwrap();
        s.open_snapshot(decode_documents(&saved).unwrap());
        edit(&mut s, crate::directives::SET, json!({"project":project_id,"directives":[]}));
        let deletion = plan(&mut s);
        assert_eq!(deletion["can_apply"], true, "{deletion}");
        edit(&mut s, APPLY_UPDATE, json!({"plan_token":deletion["plan_token"]}));
        let p = s.snapshot().unwrap();
        assert!(p.net_registry.record(managed).unwrap().class_bindings.is_empty());
        assert_eq!(p.net_registry.record(protected).unwrap().class_bindings, vec![crate::nets::ClassBinding { class: fast, origin: net_a }]);
        assert!(p.board.applied_directives.is_empty());
    }
    s.open_snapshot(before_split);

    // Split net A -> surviving A (symbols 0-1) and new branch B (symbols 2-3).
    edit(&mut s, crate::DELETE_WIRE, json!({"wire":split_wire}));
    let net_b = net_of(&s, 2);
    assert_eq!(net_of(&s, 0), net_a);
    assert_ne!(net_b, net_a);
    assert_eq!(
        s.project().unwrap().net_registry.record(net_b).unwrap().class_bindings,
        vec![crate::nets::ClassBinding { class: fast, origin: net_a }]
    );
    // Add an unrelated manual class on B so we prove it survives directive cleanup.
    let scope = s.project().unwrap().net_scope();
    edit(
        &mut s,
        crate::nets::SET_CLASSES,
        json!({"target":{"kind":"persistent","project":project_id,"scope":scope,"net":net_b},"classes":[fast, manual]}),
    );
    let after_split = s.snapshot().unwrap();

    // Case 1: Split followed by directive deletion removes (Fast, origin: A) from BOTH A and B,
    // while keeping B's manual class.
    edit(&mut s, crate::directives::SET, json!({"project":project_id,"directives":[]}));
    let del_split = plan(&mut s);
    assert_eq!(del_split["can_apply"], true, "{del_split}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":del_split["plan_token"]}));
    let p_del = s.snapshot().unwrap();
    assert!(p_del.net_registry.record(net_a).unwrap().class_bindings.is_empty());
    assert_eq!(p_del.net_registry.record(net_b).unwrap().class_bindings, vec![crate::nets::ClassBinding { class: manual, origin: net_b }]);
    assert!(p_del.board.applied_directives.is_empty());

    // Case 2: Split followed by retargeting D1 to net D removes (Fast, origin: A) from BOTH A and B
    // and assigns (Fast, origin: D) to D.
    s.open_snapshot(after_split.clone());
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_id,"directives":[{"id":dir_id,"net":net_d,"entries":[{"kind":"class","class":fast}]}]}),
    );
    let retarget_split = plan(&mut s);
    assert_eq!(retarget_split["can_apply"], true, "{retarget_split}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":retarget_split["plan_token"]}));
    let p_ret = s.snapshot().unwrap();
    assert!(p_ret.net_registry.record(net_a).unwrap().class_bindings.is_empty());
    assert_eq!(p_ret.net_registry.record(net_b).unwrap().class_bindings, vec![crate::nets::ClassBinding { class: manual, origin: net_b }]);
    assert_eq!(p_ret.net_registry.record(net_d).unwrap().class_bindings, vec![crate::nets::ClassBinding { class: fast, origin: net_d }]);

    // Case 3: Merge A with C (where C carries manual (Fast, origin: C)) into a fresh surviving net M.
    // Deleting or retargeting D1 removes ONLY (Fast, origin: A) from M and B while preserving
    // unrelated origin (Fast, origin: C) on M!
    s.open_snapshot(after_split);
    edit(&mut s, crate::nets::SET_CLASSES, json!({"target":{"kind":"persistent","project":project_id,"scope":scope,"net":net_c},"classes":[fast]}));
    edit(&mut s, CONNECT_PINS, json!({"from":{"symbol":symbols[1],"terminal":"1"},"to":{"symbol":symbols[4],"terminal":"1"}}));
    let net_m = net_of(&s, 0);
    assert_ne!(net_m, net_a);
    assert_ne!(net_m, net_c);
    assert_eq!(s.project().unwrap().net_registry.record(net_m).unwrap().class_bindings.len(), 2);
    let after_merge = s.snapshot().unwrap();

    // 3a: Merge + delete D1.
    edit(&mut s, crate::directives::SET, json!({"project":project_id,"directives":[]}));
    let del_merge = plan(&mut s);
    assert_eq!(del_merge["can_apply"], true, "{del_merge}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":del_merge["plan_token"]}));
    let p_mdel = s.snapshot().unwrap();
    assert_eq!(p_mdel.net_registry.record(net_m).unwrap().class_bindings, vec![crate::nets::ClassBinding { class: fast, origin: net_c }]);
    assert_eq!(p_mdel.net_registry.record(net_b).unwrap().class_bindings, vec![crate::nets::ClassBinding { class: manual, origin: net_b }]);
    assert!(p_mdel.board.applied_directives.is_empty());

    // 3b: Merge + retarget D1 to net D.
    s.open_snapshot(after_merge);
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_id,"directives":[{"id":dir_id,"net":net_d,"entries":[{"kind":"class","class":fast}]}]}),
    );
    let retarget_merge = plan(&mut s);
    assert_eq!(retarget_merge["can_apply"], true, "{retarget_merge}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":retarget_merge["plan_token"]}));
    let p_mret = s.snapshot().unwrap();
    assert_eq!(p_mret.net_registry.record(net_m).unwrap().class_bindings, vec![crate::nets::ClassBinding { class: fast, origin: net_c }]);
    assert_eq!(p_mret.net_registry.record(net_b).unwrap().class_bindings, vec![crate::nets::ClassBinding { class: manual, origin: net_b }]);
    assert_eq!(p_mret.net_registry.record(net_d).unwrap().class_bindings, vec![crate::nets::ClassBinding { class: fast, origin: net_d }]);
}

/// Removing and re-adding a class through single, bulk or property edits revokes directive
/// ownership atomically so subsequent directive deletion preserves the manual assignment.
#[test]
fn manual_class_remove_and_readd_detaches_directive_ownership_across_reopen() {
    for command in [crate::nets::SET_CLASSES, crate::nets::SET_CLASSES_BULK, crate::nets::SET_PROPERTIES] {
        let (mut s, mut request) = directive_fixture();
        let project_id = s.project().unwrap().id();
        let class1 = s.project().unwrap().net_classes().definitions[0].id;
        let net0: Uuid = serde_json::from_value(request["directives"][0]["net"].clone()).unwrap();
        let dir_id = Uuid::from_u128(55);
        request["directives"] = json!([{"id":dir_id,"net":net0,"entries":[{"kind":"class","class":class1}]}]);
        edit(&mut s, crate::directives::SET, request);
        let r1 = plan(&mut s);
        edit(&mut s, APPLY_UPDATE, json!({"plan_token":r1["plan_token"]}));
        assert_eq!(s.project().unwrap().board.applied_directives.classes.len(), 1);

        let before_manual_remove = encode_documents(s.snapshot().unwrap()).unwrap();
        let target = json!({"kind":"persistent","project":project_id,"scope":s.project().unwrap().net_scope(),"net":net0});
        let remove = match command {
            crate::nets::SET_PROPERTIES => json!({"targets":[target],"changes":{"remove_classes":[class1]}}),
            crate::nets::SET_CLASSES_BULK => json!({"targets":[{"target":target,"classes":[]}]}),
            _ => json!({"target":target,"classes":[]}),
        };
        edit(&mut s, command, remove);
        assert!(s.project().unwrap().board.applied_directives.classes.is_empty());
        // Undo restores both the class binding and directive ownership atomically.
        s.apply("edit.undo", &Value::Null).unwrap();
        assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before_manual_remove);
        s.apply("edit.redo", &Value::Null).unwrap();
        assert!(s.project().unwrap().board.applied_directives.classes.is_empty());

        // Manually re-add the same class on the same net, then reopen from disk before deleting D1.
        let add = match command {
            crate::nets::SET_PROPERTIES => json!({"targets":[target],"changes":{"add_classes":[class1]}}),
            crate::nets::SET_CLASSES_BULK => json!({"targets":[{"target":target,"classes":[class1]}]}),
            _ => json!({"target":target,"classes":[class1]}),
        };
        edit(&mut s, command, add);
        let saved = encode_documents(s.snapshot().unwrap()).unwrap();
        let reopened = decode_documents(&saved).unwrap();
        assert_eq!(
            decode_packed(&encode_packed(reopened.clone()).unwrap()).unwrap().project.board.applied_directives,
            reopened.board.applied_directives
        );
        s.open_snapshot(reopened);

        // Delete the directive and run Update PCB: the manually re-added binding must survive!
        edit(&mut s, crate::directives::SET, json!({"project":project_id,"directives":[]}));
        let r2 = plan(&mut s);
        assert_eq!(r2["can_apply"], true, "{r2}");
        edit(&mut s, APPLY_UPDATE, json!({"plan_token":r2["plan_token"]}));
        let p = s.snapshot().unwrap();
        assert_eq!(p.net_registry.record(net0).unwrap().class_bindings, vec![crate::nets::ClassBinding { class: class1, origin: net0 }]);
        assert!(p.board.applied_directives.is_empty());
    }

    // Also verify split + manual remove/re-add on origin A preserves A's new manual binding
    // while still cleaning up branch B's inherited directive copy across save/reopen.
    let mut s = Session::default();
    s.apply("project.new", &json!({"create_board":true})).unwrap();
    let ids = stage_parts(&mut s, 8, true);
    let symbols: Vec<_> = s.project().unwrap().symbols().iter().map(|sym| sym.id()).collect();
    let connect = |s: &mut Session, left: usize, right: usize| {
        edit(s, CONNECT_PINS, json!({"from":{"symbol":symbols[left],"terminal":"1"},"to":{"symbol":symbols[right],"terminal":"1"}}));
        s.project().unwrap().wires().last().unwrap().id()
    };
    connect(&mut s, 0, 1);
    let second_split = connect(&mut s, 1, 2);
    connect(&mut s, 2, 3);
    let split_wire = connect(&mut s, 3, 4);
    connect(&mut s, 4, 5);
    let unrelated = connect(&mut s, 6, 7);
    edit(&mut s, crate::net_classes::CREATE, json!({"name":"Fast","rules":{}}));
    let fast = s.project().unwrap().net_classes().definitions[0].id;
    let project_id = s.project().unwrap().id();
    let net_of = |s: &Session, part_idx: usize| s.project().unwrap().persistent_terminal_nets().unwrap()[&(ids[part_idx], "1".into())];
    let net_a = net_of(&s, 0);
    let dir_id = Uuid::from_u128(702);
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_id,"directives":[{"id":dir_id,"net":net_a,"entries":[{"kind":"class","class":fast}]}]}),
    );
    let r1 = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":r1["plan_token"]}));
    edit(&mut s, crate::DELETE_WIRE, json!({"wire":split_wire}));
    let net_b = net_of(&s, 4);
    let target_a = json!({"kind":"persistent","project":project_id,"scope":s.project().unwrap().net_scope(),"net":net_a});
    edit(&mut s, crate::nets::SET_CLASSES, json!({"target":target_a,"classes":[]}));
    assert!(s.project().unwrap().board.applied_directives.classes[0].origin_detached);

    // Reconcile an unrelated wire while only B carries the directive binding. The
    // surviving identity of A must not give it ownership of an absent assignment.
    let detached = s.snapshot().unwrap();
    edit(&mut s, crate::DELETE_WIRE, json!({"wire":unrelated}));
    assert_eq!(net_of(&s, 0), net_a);
    assert_eq!(net_of(&s, 4), net_b);
    assert!(s.project().unwrap().board.applied_directives.classes[0].origin_detached);
    let target_b = json!({"kind":"persistent","project":project_id,"scope":s.project().unwrap().net_scope(),"net":net_b});
    edit(&mut s, crate::nets::SET_CLASSES, json!({"target":target_b,"classes":[]}));
    assert!(s.project().unwrap().board.applied_directives.classes.is_empty());
    s.open_snapshot(detached);
    edit(&mut s, crate::nets::SET_CLASSES, json!({"target":target_a,"classes":[fast]}));
    let reopened = decode_documents(&encode_documents(s.snapshot().unwrap()).unwrap()).unwrap();
    assert!(reopened.board.applied_directives.classes[0].origin_detached);
    let check_delete = |s: &mut Session, manual: &[Uuid]| {
        let saved = encode_documents(s.snapshot().unwrap()).unwrap();
        s.open_snapshot(decode_documents(&saved).unwrap());
        edit(s, crate::directives::SET, json!({"project":project_id,"directives":[]}));
        let r2 = plan(s);
        assert_eq!(r2["can_apply"], true, "{r2}");
        edit(s, APPLY_UPDATE, json!({"plan_token":r2["plan_token"]}));
        let p = decode_documents(&encode_documents(s.snapshot().unwrap()).unwrap()).unwrap();
        for &net in manual {
            assert_eq!(p.net_registry.record(net).unwrap().class_bindings, vec![crate::nets::ClassBinding { class: fast, origin: net_a }]);
        }
        assert!(p.net_registry.record(net_b).unwrap().class_bindings.is_empty());
        assert!(p.board.applied_directives.is_empty());
    };
    check_delete(&mut s, &[net_a]);

    s.open_snapshot(reopened.clone());
    let net_c = net_of(&s, 6);
    connect(&mut s, 3, 6);
    let merged = net_of(&s, 0);
    assert_ne!(merged, net_a);
    assert_ne!(merged, net_c);
    check_delete(&mut s, &[merged]);

    s.open_snapshot(reopened);
    edit(&mut s, crate::DELETE_WIRE, json!({"wire":second_split}));
    let branch = net_of(&s, 2);
    assert_ne!(branch, net_a);
    check_delete(&mut s, &[net_a, branch]);
}

fn pair_directive(id: u128, positive: Uuid, negative: Uuid, name: &str) -> Value {
    json!({"id":Uuid::from_u128(id),"net":positive,"entries":[{"kind":"pair","negative":negative,"name":name,"gap_nm":150000}]})
}

fn apply_directives(s: &mut Session, directives: Value) {
    let project = s.project().unwrap().id();
    edit(s, crate::directives::SET, json!({"project":project,"directives":directives}));
    let review = plan(s);
    assert_eq!(review["can_apply"], true, "{review}");
    edit(s, APPLY_UPDATE, json!({"plan_token":review["plan_token"]}));
}

#[test]
fn directive_pair_recreation_preserves_historical_matching_group_members() {
    use crate::board::matching_groups;

    let (mut s, nets) = directive_nets(3);
    let original = json!([pair_directive(55, nets[0], nets[1], "Link")]);
    apply_directives(&mut s, original.clone());
    // Reserve both the original ID and its first fallback in successive removal cycles.
    for name in ["First", "Second"] {
        let id = s.project().unwrap().differential_pairs()[0].id;
        apply_directives(&mut s, json!([pair_directive(55, nets[0], nets[2], "Link")]));
        let pair = &s.project().unwrap().differential_pairs()[0];
        assert_eq!((pair.id, pair.negative), (id, nets[2]));
        let member = json!({"kind":"pair","pair":id});
        edit(
            &mut s,
            matching_groups::CREATE,
            json!({"name":name,"members":[{"kind":"net","net":nets[1]},member],"tolerance":{"kind":"absolute","length_nm":500000}}),
        );
        apply_directives(&mut s, json!([]));
        assert!(s.project().unwrap().differential_pairs().is_empty());
        let saved = encode_documents(s.snapshot().unwrap()).unwrap();
        s.open_snapshot(decode_documents(&saved).unwrap());
        apply_directives(&mut s, original.clone());
        let replacement = s.project().unwrap().differential_pairs()[0].id;
        assert_ne!(replacement, id);
        s.open_snapshot(decode_documents(&saved).unwrap());
        apply_directives(&mut s, original.clone());
        assert_eq!(s.project().unwrap().differential_pairs()[0].id, replacement);
        let groups = s.project().unwrap().inspect_matching_groups();
        assert!(groups.iter().any(|group| group["name"] == name && group["historical_members"] == json!([member])));
        let report = s.execute(matching_groups::report::REPORT, &json!({})).unwrap();
        for (index, group) in groups.iter().enumerate() {
            let historical = &group["members"][1];
            assert_eq!(group["historical_members"], json!([historical]));
            let row = &report["matching_group_report"]["groups"][index]["members"][1];
            assert_eq!(&row["member"], historical);
            assert_eq!(row["status"], "unavailable", "{row}");
            assert_eq!(row["length_nm"], Value::Null);
        }
    }
}

#[test]
fn directive_pairs_swap_endpoints_in_one_update_but_reject_overlap_and_unreviewed_changes() {
    let (mut s, nets) = directive_nets(4);
    let project = s.project().unwrap().id();
    let request = |first, second| json!([pair_directive(55, nets[0], first, "First"), pair_directive(56, nets[2], second, "Second")]);
    apply_directives(&mut s, request(nets[1], nets[3]));
    let initial = s.snapshot().unwrap();
    let owned = &initial.board.applied_directives.pairs;
    let swap = request(nets[3], nets[1]);
    edit(&mut s, crate::directives::SET, json!({"project":project,"directives":swap}));
    assert_eq!(s.inspect()["project"]["directives_needing_review"], json!([]));
    let before = encode_documents(s.snapshot().unwrap()).unwrap();
    let review = plan(&mut s);
    assert_eq!(review["can_apply"], true, "{review}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":review["plan_token"]}));
    let updated = s.snapshot().unwrap();
    assert_eq!(updated.differential_pairs().len(), 2);
    for (index, negative) in [nets[3], nets[1]].into_iter().enumerate() {
        let old = &owned[index];
        let pair = updated.differential_pairs().iter().find(|p| p.id == old.pair).unwrap();
        assert_eq!((pair.positive, pair.negative), (old.positive, negative));
        let applied = &updated.board.applied_directives.pairs[index];
        assert_eq!((applied.directive, applied.pair, applied.negative), (old.directive, old.pair, negative));
    }
    s.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);

    let mut unresolved = swap.clone();
    unresolved[1]["topology_changed"] = json!(true);
    for (directives, manual) in [(request(nets[3], nets[3]), false), (unresolved, false), (swap, true)] {
        s.open_snapshot(initial.clone());
        if manual {
            edit(&mut s, crate::nets::UPDATE_PAIR, json!({"pair":owned[1].pair,"positive":nets[2],"negative":nets[3],"name":"Manual"}));
        }
        edit(&mut s, crate::directives::SET, json!({"project":project,"directives":directives}));
        let snapshot = s.snapshot().unwrap();
        let blocked = plan(&mut s);
        assert_eq!(blocked["can_apply"], false, "{blocked}");
        assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":s.revision()})).is_err());
        assert!(Arc::ptr_eq(&snapshot, &s.snapshot().unwrap()));
    }
}

/// F3: Explicitly removing (or manually updating) a directive-created pair detaches its directive
/// ownership atomically so recreating the pair with the same UUID, name and members survives
/// subsequent directive deletion.
#[test]
fn manual_pair_remove_and_recreate_same_id_detaches_directive_ownership() {
    let (mut s, mut request) = directive_fixture();
    let project_id = s.project().unwrap().id();
    let net0: Uuid = serde_json::from_value(request["directives"][0]["net"].clone()).unwrap();
    let net2: Uuid = serde_json::from_value(request["directives"][0]["entries"][2]["negative"].clone()).unwrap();
    let dir_id = Uuid::from_u128(55);
    request["directives"] = json!([{"id":dir_id,"net":net0,"entries":[{"kind":"pair","negative":net2,"name":"Link","gap_nm":150000}]}]);
    edit(&mut s, crate::directives::SET, request);
    let r1 = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":r1["plan_token"]}));
    let pair_id = s.project().unwrap().differential_pairs()[0].id;
    assert_eq!(s.project().unwrap().board.applied_directives.pairs.len(), 1);

    // Case 1: Remove managed pair via nets.remove_pair, verify atomic undo, then manually recreate
    // with the exact same UUID, name and members.
    let before_remove = encode_documents(s.snapshot().unwrap()).unwrap();
    edit(&mut s, crate::nets::REMOVE_PAIR, json!({"pair":pair_id}));
    assert!(s.project().unwrap().board.applied_directives.pairs.is_empty());
    s.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before_remove);
    let after_apply = s.snapshot().unwrap();
    s.apply("edit.redo", &Value::Null).unwrap();
    assert!(s.project().unwrap().board.applied_directives.pairs.is_empty());

    edit(&mut s, crate::nets::CREATE_PAIR, json!({"pair":pair_id,"positive":net0,"negative":net2,"name":"Link"}));
    let reopened = decode_documents(&encode_documents(s.snapshot().unwrap()).unwrap()).unwrap();
    assert!(reopened.board.applied_directives.pairs.is_empty());
    s.open_snapshot(reopened);

    edit(&mut s, crate::directives::SET, json!({"project":project_id,"directives":[]}));
    let r2 = plan(&mut s);
    assert_eq!(r2["can_apply"], true, "{r2}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":r2["plan_token"]}));
    let p = s.snapshot().unwrap();
    assert_eq!(p.differential_pairs().len(), 1);
    assert_eq!(p.differential_pairs()[0].id, pair_id);
    assert_eq!(p.differential_pairs()[0].name, "Link");
    assert_eq!((p.differential_pairs()[0].positive, p.differential_pairs()[0].negative), (net0, net2));
    assert!(p.board.applied_directives.is_empty());

    // Case 2: Manually updating a managed pair (even if later renamed back to its original name)
    // also detaches ownership so deleting the directive preserves the user's pair.
    s.open_snapshot(after_apply);
    edit(&mut s, crate::nets::UPDATE_PAIR, json!({"pair":pair_id,"positive":net0,"negative":net2,"name":"ManualTemp"}));
    assert!(s.project().unwrap().board.applied_directives.pairs.is_empty());
    edit(&mut s, crate::nets::UPDATE_PAIR, json!({"pair":pair_id,"positive":net0,"negative":net2,"name":"Link"}));
    edit(&mut s, crate::directives::SET, json!({"project":project_id,"directives":[]}));
    let r3 = plan(&mut s);
    assert_eq!(r3["can_apply"], true, "{r3}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":r3["plan_token"]}));
    let p2 = s.snapshot().unwrap();
    assert_eq!(p2.differential_pairs().len(), 1);
    assert_eq!(p2.differential_pairs()[0].id, pair_id);
    assert!(p2.board.applied_directives.is_empty());
}

/// F1: Manually removing, updating or rule-set importing a directive-created rule detaches
/// ownership atomically so reimporting under the same UUID (renamed or identical) survives
/// directive deletion and blocks conflicting directive edits, while no-ops keep ownership.
#[test]
fn manual_rule_remove_and_reimport_same_id_detaches_directive_ownership() {
    let import_set = |s: &mut Session, document: &Value, options: Value| {
        let mut params = options;
        params["document"] = document.clone();
        let review = s.execute(crate::rule_set::PREVIEW, &params).unwrap();
        assert_eq!((&review["unresolved"], &review["errors"]), (&json!([]), &json!([])), "{review}");
        params["acceptance"] = review["acceptance"].clone();
        edit(s, crate::rule_set::IMPORT, params);
    };

    let (mut s, mut request) = directive_fixture();
    let project_id = s.project().unwrap().id();
    let net0: Uuid = serde_json::from_value(request["directives"][0]["net"].clone()).unwrap();
    let dir_id = Uuid::from_u128(55);
    request["directives"] = json!([{
        "id": dir_id,
        "net": net0,
        "entries": [{"kind": "rule", "property": "clearance_nm", "value_nm": 250_000, "priority": 7}]
    }]);
    edit(&mut s, crate::directives::SET, request.clone());
    let r1 = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token": r1["plan_token"]}));
    let created = s.project().unwrap().design_rules()[0].clone();
    assert_eq!(created.revision, 1);
    assert_eq!(s.project().unwrap().board.applied_directives.rules.len(), 1);

    // No-op rules.update and no-op rules.import_set preserve directive ownership.
    let exported = s.execute(crate::rule_set::EXPORT, &json!({"name": "Exported"})).unwrap()["rule_set"].clone();
    let noop_def = json!({
        "name": created.name,
        "kind": created.kind,
        "scope": created.scope,
        "value_nm": created.value_nm,
        "priority": created.priority,
        "enabled": created.enabled
    });
    let rev_before_noop = s.revision();
    edit(&mut s, crate::design_rules::UPDATE, json!({"rule": created.id, "definition": noop_def}));
    assert_eq!(s.revision(), rev_before_noop);
    import_set(&mut s, &exported, json!({}));
    assert_eq!(s.revision(), rev_before_noop);
    assert_eq!(s.project().unwrap().board.applied_directives.rules.len(), 1);
    let after_apply = s.snapshot().unwrap();

    // Case 1: Export -> rules.remove (verify atomic undo/redo) -> renamed same-ID import (rev 1) ->
    // save/reopen -> delete directive -> full Apply: imported rule survives.
    let before_remove = encode_documents(s.snapshot().unwrap()).unwrap();
    edit(&mut s, crate::design_rules::REMOVE, json!({"rule": created.id}));
    assert!(s.project().unwrap().board.applied_directives.rules.is_empty());
    s.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before_remove);
    s.apply("edit.redo", &Value::Null).unwrap();
    assert!(s.project().unwrap().board.applied_directives.rules.is_empty());

    let mut renamed = exported.clone();
    renamed["scoped_rules"][0]["name"] = json!("User renamed clearance");
    import_set(&mut s, &renamed, json!({}));
    assert_eq!(s.project().unwrap().design_rules()[0].id, created.id);
    assert_eq!(s.project().unwrap().design_rules()[0].revision, 1);
    assert_eq!(s.project().unwrap().design_rules()[0].name, "User renamed clearance");
    assert!(s.project().unwrap().board.applied_directives.rules.is_empty());

    // Undo/redo across import and reopen preserves detached state.
    let after_import = encode_documents(s.snapshot().unwrap()).unwrap();
    s.apply("edit.undo", &Value::Null).unwrap();
    assert!(s.project().unwrap().design_rules().is_empty());
    s.apply("edit.redo", &Value::Null).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), after_import);
    let reopened = decode_documents(&after_import).unwrap();
    assert!(reopened.board.applied_directives.rules.is_empty());
    s.open_snapshot(reopened);

    edit(&mut s, crate::directives::SET, json!({"project": project_id, "directives": []}));
    let r2 = plan(&mut s);
    assert_eq!(r2["can_apply"], true, "{r2}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token": r2["plan_token"]}));
    let p_after_delete = s.snapshot().unwrap();
    assert_eq!(p_after_delete.design_rules().len(), 1);
    assert_eq!(p_after_delete.design_rules()[0].id, created.id);
    assert_eq!(p_after_delete.design_rules()[0].name, "User renamed clearance");
    assert!(p_after_delete.board.applied_directives.is_empty());

    // Case 2: Reimporting with the exact original generated name after rules.remove still stays
    // manual (deletion preserves it; conflicting directive edit blocks Apply instead of overwriting).
    s.open_snapshot(after_apply.clone());
    edit(&mut s, crate::design_rules::REMOVE, json!({"rule": created.id}));
    import_set(&mut s, &exported, json!({}));
    assert!(s.project().unwrap().board.applied_directives.rules.is_empty());
    let mut edited_req = request.clone();
    edited_req["directives"][0]["entries"][0]["value_nm"] = json!(280_000);
    edit(&mut s, crate::directives::SET, edited_req);
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false, "{blocked}");
    assert!(blocked["directives"]["conflicts"].to_string().contains("250000"));
    edit(&mut s, crate::directives::SET, json!({"project": project_id, "directives": []}));
    let r3 = plan(&mut s);
    assert_eq!(r3["can_apply"], true, "{r3}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token": r3["plan_token"]}));
    assert_eq!(s.project().unwrap().design_rules().len(), 1);
    assert_eq!(s.project().unwrap().design_rules()[0].id, created.id);

    // Case 3: Rule-set import removing a managed rule revokes ownership atomically (undo restores),
    // and modifying one managed rule revokes only that rule while keeping an untouched sibling rule
    // eligible for genuine in-place directive edits.
    s.open_snapshot(after_apply);
    let mut two_rules = request;
    two_rules["directives"][0]["entries"] = json!([
        {"kind": "rule", "property": "clearance_nm", "value_nm": 250_000, "priority": 7},
        {"kind": "rule", "property": "min_track_width_nm", "value_nm": 180_000, "priority": 4}
    ]);
    edit(&mut s, crate::directives::SET, two_rules.clone());
    let r4 = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token": r4["plan_token"]}));
    assert_eq!(s.project().unwrap().board.applied_directives.rules.len(), 2);
    let width_id = s.project().unwrap().design_rules().iter().find(|r| r.kind == crate::net_classes::Property::MinTrackWidthNm).unwrap().id;

    let exported_two = s.execute(crate::rule_set::EXPORT, &json!({"name": "Two"})).unwrap()["rule_set"].clone();
    let mut drop_clearance = exported_two.clone();
    drop_clearance["scoped_rules"].as_array_mut().unwrap().retain(|r| r["id"] != json!(created.id));
    let before_drop = encode_documents(s.snapshot().unwrap()).unwrap();
    import_set(&mut s, &drop_clearance, json!({"remove_missing": true, "apply_looser_limits": true}));
    assert_eq!(s.project().unwrap().board.applied_directives.rules.len(), 1);
    assert_eq!(s.project().unwrap().board.applied_directives.rules[0].rule, width_id);
    s.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before_drop);
    s.apply("edit.redo", &Value::Null).unwrap();
    // Reimporting the dropped rule keeps it manual while the untouched width rule updates in place.
    import_set(&mut s, &exported_two, json!({}));
    assert_eq!(s.project().unwrap().board.applied_directives.rules.len(), 1);
    assert_eq!(s.project().unwrap().board.applied_directives.rules[0].rule, width_id);

    // Modifying one rule via rule_set.import detaches only that rule (verified on a snapshot copy).
    let before_rename_import = s.snapshot().unwrap();
    let mut rename_width = exported_two.clone();
    for rule in rename_width["scoped_rules"].as_array_mut().unwrap() {
        if rule["id"] == json!(width_id) {
            rule["name"] = json!("Imported width name");
        }
    }
    import_set(&mut s, &rename_width, json!({}));
    assert!(s.project().unwrap().board.applied_directives.rules.is_empty());
    s.open_snapshot(before_rename_import);

    two_rules["directives"][0]["entries"] = json!([{"kind": "rule", "property": "min_track_width_nm", "value_nm": 200_000, "priority": 4}]);
    edit(&mut s, crate::directives::SET, two_rules);
    let r5 = plan(&mut s);
    assert_eq!(r5["can_apply"], true, "{r5}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token": r5["plan_token"]}));
    let final_p = s.snapshot().unwrap();
    assert!(final_p.design_rules().iter().any(|r| r.id == created.id && r.value_nm == 250_000));
    let width_rule = final_p.design_rules().iter().find(|r| r.id == width_id).unwrap();
    assert_eq!(width_rule.value_nm, 200_000);
    assert_eq!(width_rule.revision, 2);
    assert_eq!(final_p.board.applied_directives.rules.len(), 1);
    assert_eq!(final_p.board.applied_directives.rules[0].rule, width_id);
}

/// Clipboard and board edits check a geometry copy without the net registry. Transferred
/// electrical targets and rules scoped to exact nets must not refuse them, and survive unchanged.
#[test]
fn directive_transfer_keeps_clipboard_and_board_deletion_available() {
    let (mut s, request) = directive_fixture();
    edit(&mut s, crate::directives::SET, request);
    let review = plan(&mut s);
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":review["plan_token"]}));
    let negative = s.project().unwrap().differential_pairs()[0].negative;
    let rule = json!({"name":"Negative clearance","kind":"clearance_nm","scope":{"nets":[negative]},"value_nm":200_000,"priority":0,
        "enabled":{"live":true,"full":true}});
    edit(&mut s, crate::design_rules::CREATE, json!({"definition":rule}));
    let transferred = s.snapshot().unwrap();
    assert_eq!(transferred.design_rules().iter().filter(|rule| rule.scope.nets.is_some()).count(), 2);
    assert!(!transferred.board.electrical_targets.is_empty());
    let sheet = transferred.sheet_target();
    let texts = |s: &Session| s.project().unwrap().for_sheet(sheet).unwrap().inspect_schematic()["texts"].as_array().cloned().unwrap_or_default();
    edit(&mut s, "schematic.place_text", json!({"text":"Note","x_nm":0,"y_nm":0}));
    let items = json!({"symbols":[],"wires":[],"texts":[texts(&s)[0]["id"]]});
    let copied = s.execute(crate::clipboard::COPY, &json!({"items":items,"expected_revision":s.revision()})).unwrap();
    edit(&mut s, crate::clipboard::PASTE, json!({"text":copied["clipboard"],"x_nm":0,"y_nm":10_000_000}));
    assert_eq!(texts(&s).len(), 2);
    edit(&mut s, crate::clipboard::CUT, json!({"items":items}));
    assert_eq!(texts(&s).len(), 1);
    let component = *s.project().unwrap().components.first_key_value().unwrap().0;
    edit(&mut s, PLACE_ASSIGNED_FOOTPRINT, json!({"component":format!("component-{component}"),"x_nm":0,"y_nm":0}));
    let placed = s.project().unwrap().board.footprints().len();
    assert_eq!(placed, transferred.board.footprints().len() + 1);
    let footprint = s.project().unwrap().board.footprints().iter().find(|footprint| footprint.component == component).unwrap().id;
    edit(&mut s, crate::board::clipboard::DELETE, json!({"items":{"footprints":[format!("footprint-{footprint}")]}}));
    let after = s.snapshot().unwrap();
    assert_eq!(after.board.footprints().len(), transferred.board.footprints().len());
    assert_eq!(after.design_rules(), transferred.design_rules());
    assert_eq!(after.board.electrical_targets, transferred.board.electrical_targets);
    assert_eq!(after.differential_pairs(), transferred.differential_pairs());
}

#[test]
fn directive_transfer_blocks_contradictory_via_limits_on_empty_board() {
    let (mut s, request) = directive_fixture();
    let project = &request["project"];
    let net = &request["directives"][0]["net"];
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project,"directives":[{"id":Uuid::from_u128(61),"net":net,"entries":[
            {"kind":"rule","property":"min_via_diameter_nm","value_nm":800_000,"priority":1},
            {"kind":"rule","property":"max_via_diameter_nm","value_nm":600_000,"priority":1}
        ]}]}),
    );
    let before = encode_documents(s.snapshot().unwrap()).unwrap();
    let before_arc = s.snapshot().unwrap();
    let rev = s.revision();
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false, "{blocked}");
    let conflicts = blocked["directives"]["conflicts"].to_string();
    assert!(conflicts.contains("Minimum exceeds maximum."), "{conflicts}");
    assert!(conflicts.contains("min_via_diameter_nm") && conflicts.contains("max_via_diameter_nm"), "{conflicts}");
    assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":rev})).is_err());
    assert_eq!(s.revision(), rev);
    assert!(Arc::ptr_eq(&before_arc, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
    assert!(s.project().unwrap().design_rules().is_empty());

    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project,"directives":[{"id":Uuid::from_u128(61),"net":net,"entries":[
            {"kind":"rule","property":"min_via_diameter_nm","value_nm":600_000,"priority":1},
            {"kind":"rule","property":"max_via_diameter_nm","value_nm":800_000,"priority":1}
        ]}]}),
    );
    let valid = plan(&mut s);
    assert_eq!(valid["can_apply"], true, "{valid}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":valid["plan_token"]}));
    assert_eq!(s.project().unwrap().design_rules().len(), 2);
}

#[test]
fn directive_transfer_blocks_pair_member_as_reference_across_directives() {
    let (mut s, request) = directive_fixture();
    let project = &request["project"];
    let p_net = &request["directives"][0]["net"];
    let n_net = &request["directives"][0]["entries"][2]["negative"];
    let third_net = &request["directives"][0]["entries"][3]["net"];
    let pair_entry = json!({"kind":"pair","negative":n_net,"name":"Link","gap_nm":150_000});

    for directives in [
        json!([
            {"id":Uuid::from_u128(71),"net":p_net,"entries":[&pair_entry]},
            {"id":Uuid::from_u128(72),"net":p_net,"entries":[{"kind":"reference","net":n_net}]}
        ]),
        json!([
            {"id":Uuid::from_u128(71),"net":p_net,"entries":[{"kind":"reference","net":n_net}]},
            {"id":Uuid::from_u128(72),"net":p_net,"entries":[&pair_entry]}
        ]),
        json!([
            {"id":Uuid::from_u128(71),"net":p_net,"entries":[&pair_entry]},
            {"id":Uuid::from_u128(72),"net":n_net,"entries":[{"kind":"reference","net":p_net}]}
        ]),
    ] {
        edit(&mut s, crate::directives::SET, json!({"project":project,"directives":directives}));
        let before = s.snapshot().unwrap();
        let rev = s.revision();
        let blocked = plan(&mut s);
        assert_eq!(blocked["can_apply"], false, "{blocked}");
        assert!(blocked["directives"]["conflicts"].to_string().contains("reference"), "{blocked}");
        assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":rev})).is_err());
        assert_eq!(s.revision(), rev);
        assert!(Arc::ptr_eq(&before, &s.snapshot().unwrap()));
        assert!(s.project().unwrap().differential_pairs().is_empty());
    }

    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project,"directives":[
            {"id":Uuid::from_u128(71),"net":p_net,"entries":[{"kind":"reference","net":third_net}]},
            {"id":Uuid::from_u128(72),"net":p_net,"entries":[&pair_entry]}
        ]}),
    );
    let valid = plan(&mut s);
    assert_eq!(valid["can_apply"], true, "{valid}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":valid["plan_token"]}));
    assert_eq!(s.project().unwrap().differential_pairs().len(), 1);
    assert_eq!(s.project().unwrap().board.electrical_targets.len(), 2);
}

#[test]
fn directive_transfer_blocks_conflicting_class_thermal_settings() {
    let (mut s, request) = directive_fixture();
    let project = &request["project"];
    let net_value = &request["directives"][0]["net"];
    let net: Uuid = serde_json::from_value(net_value.clone()).unwrap();

    edit(&mut s, crate::net_classes::CREATE, json!({"name":"SolidOnly","rules":{},"thermal":{"connection":"solid"}}));
    edit(&mut s, crate::net_classes::CREATE, json!({"name":"ThermalOnly","rules":{},"thermal":{"connection":"thermal"}}));
    edit(
        &mut s,
        crate::net_classes::CREATE,
        json!({"name":"ThermalA","rules":{},"thermal":{"connection":"solid","thermal_gap_nm":300_000,"spoke_width_nm":250_000}}),
    );
    edit(
        &mut s,
        crate::net_classes::CREATE,
        json!({"name":"ThermalB","rules":{},"thermal":{"connection":"thermal","thermal_gap_nm":450_000,"spoke_width_nm":350_000}}),
    );
    edit(
        &mut s,
        crate::net_classes::CREATE,
        json!({"name":"ThermalAgree","rules":{},"thermal":{"connection":"solid","thermal_gap_nm":300_000,"spoke_width_nm":250_000}}),
    );
    let class_id = |s: &Session, name: &str| s.project().unwrap().net_classes().definitions.iter().find(|d| d.name == name).unwrap().id;
    let solid_only = class_id(&s, "SolidOnly");
    let thermal_only = class_id(&s, "ThermalOnly");
    let thermal_a = class_id(&s, "ThermalA");
    let thermal_b = class_id(&s, "ThermalB");
    let thermal_agree = class_id(&s, "ThermalAgree");

    // Opposing connection only (solid vs thermal) with empty dimensional rules must block Apply.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project,"directives":[{"id":Uuid::from_u128(81),"net":net_value,"entries":[
            {"kind":"class","class":solid_only},
            {"kind":"class","class":thermal_only}
        ]}]}),
    );
    let before = encode_documents(s.snapshot().unwrap()).unwrap();
    let before_arc = s.snapshot().unwrap();
    let rev = s.revision();
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false, "{blocked}");
    let conflicts = blocked["directives"]["conflicts"].to_string();
    assert!(conflicts.contains(&net.to_string()), "{conflicts}");
    assert!(conflicts.contains("connection"), "{conflicts}");
    assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":rev})).is_err());
    assert_eq!(s.revision(), rev);
    assert!(Arc::ptr_eq(&before_arc, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
    assert!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.is_empty());

    // Opposing connection, thermal_gap_nm and spoke_width_nm surface every conflicting setting.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project,"directives":[{"id":Uuid::from_u128(81),"net":net_value,"entries":[
            {"kind":"class","class":thermal_a},
            {"kind":"class","class":thermal_b}
        ]}]}),
    );
    let before = encode_documents(s.snapshot().unwrap()).unwrap();
    let before_arc = s.snapshot().unwrap();
    let rev = s.revision();
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false, "{blocked}");
    let conflicts = blocked["directives"]["conflicts"].to_string();
    assert!(conflicts.contains(&net.to_string()), "{conflicts}");
    assert!(conflicts.contains("connection") && conflicts.contains("thermal_gap_nm") && conflicts.contains("spoke_width_nm"), "{conflicts}");
    assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":rev})).is_err());
    assert_eq!(s.revision(), rev);
    assert!(Arc::ptr_eq(&before_arc, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
    assert!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.is_empty());

    // Agreeing thermal settings across two classes pass preview and apply both memberships.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project,"directives":[{"id":Uuid::from_u128(81),"net":net_value,"entries":[
            {"kind":"class","class":thermal_a},
            {"kind":"class","class":thermal_agree}
        ]}]}),
    );
    let valid = plan(&mut s);
    assert_eq!(valid["can_apply"], true, "{valid}");
    assert!(valid["directives"]["conflicts"].as_array().unwrap().is_empty(), "{valid}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":valid["plan_token"]}));
    let assigned: BTreeSet<_> = s.project().unwrap().net_registry.record(net).unwrap().class_bindings.iter().map(|b| b.class).collect();
    assert_eq!(assigned, BTreeSet::from([thermal_a, thermal_agree]));
}

#[test]
fn directive_transfer_resolves_complementary_classes_regardless_of_order() {
    let (mut s, request) = directive_fixture();
    let project = &request["project"];
    let net_value = &request["directives"][0]["net"];
    let net: Uuid = serde_json::from_value(net_value.clone()).unwrap();

    edit(&mut s, crate::net_classes::CREATE, json!({"name":"MinWidth500","rules":{"min_track_width_nm":500_000}}));
    edit(&mut s, crate::net_classes::CREATE, json!({"name":"PrefWidth500","rules":{"preferred_track_width_nm":500_000}}));
    edit(&mut s, crate::net_classes::CREATE, json!({"name":"PrefWidth300","rules":{"preferred_track_width_nm":300_000}}));
    edit(&mut s, crate::net_classes::CREATE, json!({"name":"ViaDrill450","rules":{"preferred_via_drill_nm":450_000}}));
    edit(&mut s, crate::net_classes::CREATE, json!({"name":"ViaDia750","rules":{"preferred_via_diameter_nm":750_000}}));
    let class_id = |s: &Session, name: &str| s.project().unwrap().net_classes().definitions.iter().find(|d| d.name == name).unwrap().id;
    let min_w = class_id(&s, "MinWidth500");
    let pref_w = class_id(&s, "PrefWidth500");
    let bad_pref_w = class_id(&s, "PrefWidth300");
    let via_drill = class_id(&s, "ViaDrill450");
    let via_dia = class_id(&s, "ViaDia750");

    // Complementary track-width classes pass in either entry order and when split across directives.
    for directives in [
        json!([{"id":Uuid::from_u128(91),"net":net_value,"entries":[{"kind":"class","class":min_w},{"kind":"class","class":pref_w}]}]),
        json!([{"id":Uuid::from_u128(91),"net":net_value,"entries":[{"kind":"class","class":pref_w},{"kind":"class","class":min_w}]}]),
        json!([
            {"id":Uuid::from_u128(91),"net":net_value,"entries":[{"kind":"class","class":min_w}]},
            {"id":Uuid::from_u128(92),"net":net_value,"entries":[{"kind":"class","class":pref_w}]}
        ]),
        json!([
            {"id":Uuid::from_u128(91),"net":net_value,"entries":[{"kind":"class","class":pref_w}]},
            {"id":Uuid::from_u128(92),"net":net_value,"entries":[{"kind":"class","class":min_w}]}
        ]),
    ] {
        edit(&mut s, crate::directives::SET, json!({"project":project,"directives":directives}));
        let valid = plan(&mut s);
        assert_eq!(valid["can_apply"], true, "{valid}");
        assert!(valid["directives"]["conflicts"].as_array().unwrap().is_empty(), "{valid}");
        edit(&mut s, APPLY_UPDATE, json!({"plan_token":valid["plan_token"]}));
        let assigned: BTreeSet<_> = s.project().unwrap().net_registry.record(net).unwrap().class_bindings.iter().map(|b| b.class).collect();
        assert_eq!(assigned, BTreeSet::from([min_w, pref_w]));
        s.apply("edit.undo", &Value::Null).unwrap();
        assert!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.is_empty());
    }

    // Complementary via classes pass in either entry order and when split across directives.
    for directives in [
        json!([{"id":Uuid::from_u128(93),"net":net_value,"entries":[{"kind":"class","class":via_drill},{"kind":"class","class":via_dia}]}]),
        json!([{"id":Uuid::from_u128(93),"net":net_value,"entries":[{"kind":"class","class":via_dia},{"kind":"class","class":via_drill}]}]),
        json!([
            {"id":Uuid::from_u128(93),"net":net_value,"entries":[{"kind":"class","class":via_drill}]},
            {"id":Uuid::from_u128(94),"net":net_value,"entries":[{"kind":"class","class":via_dia}]}
        ]),
    ] {
        edit(&mut s, crate::directives::SET, json!({"project":project,"directives":directives}));
        let valid = plan(&mut s);
        assert_eq!(valid["can_apply"], true, "{valid}");
        assert!(valid["directives"]["conflicts"].as_array().unwrap().is_empty(), "{valid}");
        edit(&mut s, APPLY_UPDATE, json!({"plan_token":valid["plan_token"]}));
        let assigned: BTreeSet<_> = s.project().unwrap().net_registry.record(net).unwrap().class_bindings.iter().map(|b| b.class).collect();
        assert_eq!(assigned, BTreeSet::from([via_drill, via_dia]));
        s.apply("edit.undo", &Value::Null).unwrap();
        assert!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.is_empty());
    }

    // Genuinely conflicting final class sets still block Apply without mutating board state.
    for directives in [
        json!([{"id":Uuid::from_u128(95),"net":net_value,"entries":[{"kind":"class","class":min_w}]}]),
        json!([{"id":Uuid::from_u128(95),"net":net_value,"entries":[{"kind":"class","class":min_w},{"kind":"class","class":bad_pref_w}]}]),
    ] {
        edit(&mut s, crate::directives::SET, json!({"project":project,"directives":directives}));
        let before = encode_documents(s.snapshot().unwrap()).unwrap();
        let before_arc = s.snapshot().unwrap();
        let rev = s.revision();
        let blocked = plan(&mut s);
        assert_eq!(blocked["can_apply"], false, "{blocked}");
        let conflicts = blocked["directives"]["conflicts"].to_string();
        assert!(conflicts.contains("Preference is below a hard minimum."), "{conflicts}");
        assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":rev})).is_err());
        assert_eq!(s.revision(), rev);
        assert!(Arc::ptr_eq(&before_arc, &s.snapshot().unwrap()));
        assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
        assert!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.is_empty());
    }
}

#[test]
fn directive_transfer_blocks_conflicting_class_sizing_and_warns_on_missing_inputs() {
    let (mut s, request) = directive_fixture();
    let project_value = request["project"].clone();
    let project_id = s.project().unwrap().id();
    let scope = s.project().unwrap().net_scope();
    let net_value = request["directives"][0]["net"].clone();
    let net: Uuid = serde_json::from_value(net_value.clone()).unwrap();

    for name in ["Sizing1A", "Sizing2A", "Sizing1AMatch", "SizingPartial"] {
        edit(&mut s, crate::net_classes::CREATE, json!({"name":name,"rules":{}}));
    }
    let class_id = |s: &Session, name: &str| s.project().unwrap().net_classes().definitions.iter().find(|d| d.name == name).unwrap().id;
    let c_1a = class_id(&s, "Sizing1A");
    let c_2a = class_id(&s, "Sizing2A");
    let c_1a_match = class_id(&s, "Sizing1AMatch");
    let c_partial = class_id(&s, "SizingPartial");

    let set_intent = |s: &mut Session, target: Value, intent: Value| {
        edit(s, crate::nets::intent::SET, json!({"version":1,"target":target,"intent":intent}));
    };
    let class_target = |class: Uuid| json!({"kind":"net_class","project":project_id,"class":class});
    let sizing_1a = json!({"maximum_continuous_current":{"value":"1","unit":"A"},"allowed_temperature_rise":{"value":"10","unit":"K"}});
    let sizing_2a = json!({"maximum_continuous_current":{"value":"2","unit":"A"},"allowed_temperature_rise":{"value":"10","unit":"K"}});
    let sizing_partial = json!({"maximum_continuous_current":{"value":"1","unit":"A"}});
    set_intent(&mut s, class_target(c_1a), sizing_1a.clone());
    set_intent(&mut s, class_target(c_2a), sizing_2a);
    set_intent(&mut s, class_target(c_1a_match), sizing_1a);
    set_intent(&mut s, class_target(c_partial), sizing_partial);

    // Conflicting class sizing targets (1 A / 10 K vs 2 A / 10 K) block full Apply without mutation.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_value,"directives":[{"id":Uuid::from_u128(101),"net":net_value,"entries":[
            {"kind":"class","class":c_1a},
            {"kind":"class","class":c_2a}
        ]}]}),
    );
    let before = encode_documents(s.snapshot().unwrap()).unwrap();
    let before_arc = s.snapshot().unwrap();
    let rev = s.revision();
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false, "{blocked}");
    let conflicts = blocked["directives"]["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1, "{blocked}");
    let conflict = conflicts[0].as_str().unwrap();
    assert!(conflict.contains(&net.to_string()), "{conflict}");
    assert!(conflict.contains(&c_1a.to_string()) && conflict.contains(&c_2a.to_string()), "{conflict}");
    assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":rev})).is_err());
    assert_eq!(s.revision(), rev);
    assert!(Arc::ptr_eq(&before_arc, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
    assert!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.is_empty());

    // Missing sizing input surfaces an UNRESOLVED warning without blocking unverified impedance transfer.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_value,"directives":[{"id":Uuid::from_u128(102),"net":net_value,"entries":[
            {"kind":"class","class":c_partial},
            {"kind":"impedance","target_milliohms":50000}
        ]}]}),
    );
    let warning = plan(&mut s);
    assert_eq!(warning["can_apply"], true, "{warning}");
    assert!(warning["directives"]["conflicts"].as_array().unwrap().is_empty(), "{warning}");
    let messages = warning["directives"]["messages"].as_array().unwrap();
    let sizing_warnings: Vec<_> = messages.iter().filter_map(Value::as_str).filter(|m| m.contains("min_track_width_nm sizing UNRESOLVED")).collect();
    assert_eq!(sizing_warnings.len(), 1, "{warning}");
    assert!(sizing_warnings[0].contains(&c_partial.to_string()), "{warning}");
    assert!(sizing_warnings[0].contains("allowed_temperature_rise"), "{warning}");
    assert!(messages.iter().filter_map(Value::as_str).any(|m| m.contains("50000 mΩ UNRESOLVED")), "{warning}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":warning["plan_token"]}));
    assert_eq!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.len(), 1);
    assert_eq!(s.project().unwrap().board.electrical_targets.len(), 1);
    s.apply("edit.undo", &Value::Null).unwrap();
    assert!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.is_empty());

    // Matching class sizing targets pass preview with an UNRESOLVED layer warning and apply both classes.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_value,"directives":[{"id":Uuid::from_u128(103),"net":net_value,"entries":[
            {"kind":"class","class":c_1a},
            {"kind":"class","class":c_1a_match}
        ]}]}),
    );
    let matching = plan(&mut s);
    assert_eq!(matching["can_apply"], true, "{matching}");
    assert!(matching["directives"]["conflicts"].as_array().unwrap().is_empty(), "{matching}");
    let matching_warnings: Vec<_> = matching["directives"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter(|m| m.contains("min_track_width_nm sizing"))
        .collect();
    assert_eq!(matching_warnings.len(), 1, "{matching}");
    assert!(matching_warnings[0].contains("UNRESOLVED"), "{matching}");
    assert!(matching_warnings[0].contains(&c_1a.to_string()) && matching_warnings[0].contains(&c_1a_match.to_string()), "{matching}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":matching["plan_token"]}));
    let assigned: BTreeSet<_> = s.project().unwrap().net_registry.record(net).unwrap().class_bindings.iter().map(|b| b.class).collect();
    assert_eq!(assigned, BTreeSet::from([c_1a, c_1a_match]));
    s.apply("edit.undo", &Value::Null).unwrap();
    assert!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.is_empty());

    // An explicit net-level sizing override resolves the class disagreement and allows Apply.
    let net_target = json!({"kind":"net","address":{"project":project_id,"scope":scope,"net":net}});
    set_intent(
        &mut s,
        net_target,
        json!({"maximum_continuous_current":{"value":"1.5","unit":"A"},"allowed_temperature_rise":{"value":"10","unit":"K"}}),
    );
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_value,"directives":[{"id":Uuid::from_u128(104),"net":net_value,"entries":[
            {"kind":"class","class":c_1a},
            {"kind":"class","class":c_2a}
        ]}]}),
    );
    let overridden = plan(&mut s);
    assert_eq!(overridden["can_apply"], true, "{overridden}");
    assert!(overridden["directives"]["conflicts"].as_array().unwrap().is_empty(), "{overridden}");
    let override_warnings: Vec<_> = overridden["directives"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter(|m| m.contains("min_track_width_nm sizing"))
        .collect();
    assert_eq!(override_warnings.len(), 1, "{overridden}");
    assert!(override_warnings[0].contains("1.5 A") && override_warnings[0].contains("UNRESOLVED"), "{overridden}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":overridden["plan_token"]}));
    let assigned: BTreeSet<_> = s.project().unwrap().net_registry.record(net).unwrap().class_bindings.iter().map(|b| b.class).collect();
    assert_eq!(assigned, BTreeSet::from([c_1a, c_2a]));
}

#[test]
fn directive_transfer_blocks_mixed_class_and_scoped_rule_via_conflict() {
    let (mut s, request) = directive_fixture();
    let project_value = request["project"].clone();
    let net_value = request["directives"][0]["net"].clone();
    let net: Uuid = serde_json::from_value(net_value.clone()).unwrap();

    edit(&mut s, crate::net_classes::CREATE, json!({"name":"ViaCap700","rules":{"max_via_diameter_nm":700_000}}));
    let cap_class = s.project().unwrap().net_classes().definitions.iter().find(|d| d.name == "ViaCap700").unwrap().id;

    // Mixed class max (700_000 nm) and scoped rule min (800_000 nm) on the same net blocks Apply without mutation.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_value,"directives":[{"id":Uuid::from_u128(105),"net":net_value,"entries":[
            {"kind":"class","class":cap_class},
            {"kind":"rule","property":"min_via_diameter_nm","value_nm":800_000,"priority":10}
        ]}]}),
    );
    let before = encode_documents(s.snapshot().unwrap()).unwrap();
    let before_arc = s.snapshot().unwrap();
    let rev = s.revision();
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false, "{blocked}");
    let conflicts = blocked["directives"]["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1, "{blocked}");
    let conflict = conflicts[0].as_str().unwrap();
    assert!(conflict.contains(&net.to_string()), "{conflict}");
    assert!(conflict.contains("min_via_diameter_nm") && conflict.contains("max_via_diameter_nm"), "{conflict}");
    assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":rev})).is_err());
    assert_eq!(s.revision(), rev);
    assert!(Arc::ptr_eq(&before_arc, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
    assert!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.is_empty());
    assert!(s.project().unwrap().design_rules().is_empty());

    // Compatible control (650_000 nm min <= 700_000 nm max) passes preview and applies cleanly.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_value,"directives":[{"id":Uuid::from_u128(106),"net":net_value,"entries":[
            {"kind":"class","class":cap_class},
            {"kind":"rule","property":"min_via_diameter_nm","value_nm":650_000,"priority":10}
        ]}]}),
    );
    let allowed = plan(&mut s);
    assert_eq!(allowed["can_apply"], true, "{allowed}");
    assert!(allowed["directives"]["conflicts"].as_array().unwrap().is_empty(), "{allowed}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":allowed["plan_token"]}));
    assert_eq!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.len(), 1);
    assert_eq!(s.project().unwrap().design_rules().len(), 1);
}

#[test]
fn directive_transfer_blocks_mixed_class_pref_and_scoped_min_width_with_sizing_intent() {
    let (mut s, request) = directive_fixture();
    let project_value = request["project"].clone();
    let project_id = s.project().unwrap().id();
    let net_value = request["directives"][0]["net"].clone();
    let net: Uuid = serde_json::from_value(net_value.clone()).unwrap();

    edit(&mut s, crate::net_classes::CREATE, json!({"name":"Pref250Sized","rules":{"preferred_track_width_nm":250_000}}));
    let sized_class = s.project().unwrap().net_classes().definitions.iter().find(|d| d.name == "Pref250Sized").unwrap().id;
    edit(
        &mut s,
        crate::nets::intent::SET,
        json!({
            "version": 1,
            "target": {"kind": "net_class", "project": project_id, "class": sized_class},
            "intent": {"maximum_continuous_current": {"value": "1", "unit": "A"}, "allowed_temperature_rise": {"value": "10", "unit": "K"}}
        }),
    );

    // Mixed class preferred_track_width_nm (250_000 nm) with sizing intent and scoped rule min_track_width_nm (500_000 nm)
    // must still block Apply even when layerless derived sizing is inconclusive.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_value,"directives":[{"id":Uuid::from_u128(109),"net":net_value,"entries":[
            {"kind":"class","class":sized_class},
            {"kind":"rule","property":"min_track_width_nm","value_nm":500_000,"priority":10}
        ]}]}),
    );
    let before = encode_documents(s.snapshot().unwrap()).unwrap();
    let before_arc = s.snapshot().unwrap();
    let rev = s.revision();
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false, "{blocked}");
    let conflicts = blocked["directives"]["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1, "{blocked}");
    let conflict = conflicts[0].as_str().unwrap();
    assert!(conflict.contains(&net.to_string()), "{conflict}");
    assert!(conflict.contains("preferred_track_width_nm") && conflict.contains("min_track_width_nm"), "{conflict}");
    let sizing_warnings: Vec<_> = blocked["directives"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter(|m| m.contains("min_track_width_nm sizing") && m.contains("UNRESOLVED"))
        .collect();
    assert_eq!(sizing_warnings.len(), 1, "{blocked}");
    assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":rev})).is_err());
    assert_eq!(s.revision(), rev);
    assert!(Arc::ptr_eq(&before_arc, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
    assert!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.is_empty());
    assert!(s.project().unwrap().design_rules().is_empty());

    // Compatible control (200_000 nm min <= 250_000 nm preferred) passes preview with UNRESOLVED sizing warning and applies cleanly.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_value,"directives":[{"id":Uuid::from_u128(110),"net":net_value,"entries":[
            {"kind":"class","class":sized_class},
            {"kind":"rule","property":"min_track_width_nm","value_nm":200_000,"priority":10}
        ]}]}),
    );
    let allowed = plan(&mut s);
    assert_eq!(allowed["can_apply"], true, "{allowed}");
    assert!(allowed["directives"]["conflicts"].as_array().unwrap().is_empty(), "{allowed}");
    let allowed_warnings: Vec<_> = allowed["directives"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter(|m| m.contains("min_track_width_nm sizing") && m.contains("UNRESOLVED"))
        .collect();
    assert_eq!(allowed_warnings.len(), 1, "{allowed}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":allowed["plan_token"]}));
    assert_eq!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.len(), 1);
    assert_eq!(s.project().unwrap().design_rules().len(), 1);
}

#[test]
fn directive_transfer_blocks_conflicting_class_working_voltages() {
    let (mut s, request) = directive_fixture();
    let project_value = request["project"].clone();
    let project_id = s.project().unwrap().id();
    let net_value = request["directives"][0]["net"].clone();
    let net: Uuid = serde_json::from_value(net_value.clone()).unwrap();

    for name in ["Volt5V", "Volt12V", "Volt5VMatch"] {
        edit(&mut s, crate::net_classes::CREATE, json!({"name":name,"rules":{}}));
    }
    let class_id = |s: &Session, name: &str| s.project().unwrap().net_classes().definitions.iter().find(|d| d.name == name).unwrap().id;
    let c_5v = class_id(&s, "Volt5V");
    let c_12v = class_id(&s, "Volt12V");
    let c_5v_match = class_id(&s, "Volt5VMatch");

    let set_voltage = |s: &mut Session, class: Uuid, volts: &str| {
        edit(
            s,
            crate::nets::intent::SET,
            json!({
                "version": 1,
                "target": {"kind": "net_class", "project": project_id, "class": class},
                "intent": {"working_voltage": {"magnitude": {"value": volts, "unit": "V"}, "basis": "dc", "reference": {"kind": "earth"}}}
            }),
        );
    };
    set_voltage(&mut s, c_5v, "5");
    set_voltage(&mut s, c_12v, "12");
    set_voltage(&mut s, c_5v_match, "5");

    // Conflicting working voltages (5 V vs 12 V DC to earth) block full Apply without mutation.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_value,"directives":[{"id":Uuid::from_u128(107),"net":net_value,"entries":[
            {"kind":"class","class":c_5v},
            {"kind":"class","class":c_12v}
        ]}]}),
    );
    let before = encode_documents(s.snapshot().unwrap()).unwrap();
    let before_arc = s.snapshot().unwrap();
    let rev = s.revision();
    let blocked = plan(&mut s);
    assert_eq!(blocked["can_apply"], false, "{blocked}");
    let conflicts = blocked["directives"]["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1, "{blocked}");
    let conflict = conflicts[0].as_str().unwrap();
    assert!(conflict.contains(&net.to_string()), "{conflict}");
    assert!(conflict.contains(&c_5v.to_string()) && conflict.contains(&c_12v.to_string()), "{conflict}");
    assert!(s.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":rev})).is_err());
    assert_eq!(s.revision(), rev);
    assert!(Arc::ptr_eq(&before_arc, &s.snapshot().unwrap()));
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
    assert!(s.project().unwrap().net_registry.record(net).unwrap().class_bindings.is_empty());

    // Agreeing working voltages (5 V and 5 V DC to earth) pass preview and apply both classes.
    edit(
        &mut s,
        crate::directives::SET,
        json!({"project":project_value,"directives":[{"id":Uuid::from_u128(108),"net":net_value,"entries":[
            {"kind":"class","class":c_5v},
            {"kind":"class","class":c_5v_match}
        ]}]}),
    );
    let allowed = plan(&mut s);
    assert_eq!(allowed["can_apply"], true, "{allowed}");
    assert!(allowed["directives"]["conflicts"].as_array().unwrap().is_empty(), "{allowed}");
    edit(&mut s, APPLY_UPDATE, json!({"plan_token":allowed["plan_token"]}));
    let assigned: BTreeSet<_> = s.project().unwrap().net_registry.record(net).unwrap().class_bindings.iter().map(|b| b.class).collect();
    assert_eq!(assigned, BTreeSet::from([c_5v, c_5v_match]));
}

/// Update PCB keeps a local override across a revision whose pad is unchanged.
/// The preview identifies overrides that Apply cannot carry and leaves the board untouched.
#[test]
fn revision_update_keeps_compatible_pad_overrides_and_refuses_changed_defaults() {
    use crate::board::{
        definition,
        padstack::{CopperOverride, CopperSelector, LayerFeature, PadStack, SET_PAD_PROPERTIES},
    };

    let mut original = (*definition::basic_components("header-1x02-254").unwrap()).clone();
    original.library = "override-review-fixture".into();
    original.revision = 1;
    let mut documents = serde_json::Map::new();
    documents.insert(
        "library.json".into(),
        json!({"format":crate::library::LIBRARY_FORMAT,"id":original.library,"name":"Override review fixture","license":original.license})
            .to_string()
            .into(),
    );
    for revision in 1..=3 {
        let mut item = original.clone();
        item.revision = revision;
        item.name = format!("Header revision {revision}");
        if revision == 3 {
            item.pads[0].width_nm += 40_000;
        }
        documents.insert(
            format!("footprints/header-1x02-254.r{revision}.json"),
            String::from_utf8(definition::write_saved(&item).unwrap()).unwrap().into(),
        );
    }

    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    session.execute("library.load_source", &json!({"source":"override-review","documents":documents})).unwrap();
    edit(&mut session, crate::INITIALIZE_BOARD_SETUP, json!({"copper_layers":2}));
    edit(&mut session, PLACE_RESISTOR, json!({"x_nm":0,"y_nm":0}));
    let component = session.project().unwrap().symbols()[0].component_id();
    let assign = |session: &mut Session, definition_revision, mapping: Value| {
        edit(
            session,
            ASSIGN_FOOTPRINT,
            json!({"component":component,"library":original.library,"definition":original.id,
            "definition_revision":definition_revision,"mapping":mapping}),
        );
    };
    let mapping = json!({"1":"1","2":"2"});
    assign(&mut session, 1, mapping.clone());
    edit(&mut session, PLACE_ASSIGNED_FOOTPRINT, json!({"component":component,"x_nm":0,"y_nm":0}));
    edit(&mut session, INITIALIZE_UPDATE_BASELINE, json!({}));
    let board = session.project().unwrap().boards().next().unwrap();
    let footprint = board.footprint_ids().next().unwrap();
    let placed = &session.project().unwrap().board.footprints()[0];
    let expected_blockers = json!([{"kind":"pad_override_conflict","component":placed.component,"footprint":placed.id,"pads":["1"]}]);
    let mut properties = board.pad_properties(&footprint, "1").unwrap().effective.clone();
    properties.pad_stack = Some(Box::new(PadStack {
        copper: vec![CopperOverride { layer: CopperSelector::Opposite, feature: LayerFeature::Omitted }],
        ..PadStack::default()
    }));
    edit(&mut session, SET_PAD_PROPERTIES, json!({"footprint":footprint,"pad":"1","properties":properties}));

    let assert_blocked = |session: &mut Session| {
        let reviewed = plan(session);
        assert_eq!(reviewed["can_apply"], false);
        assert_eq!(reviewed["changes"]["blockers"], expected_blockers);
        let snapshot = session.snapshot().unwrap();
        let revision = session.revision();
        let error = session.apply(APPLY_UPDATE, &json!({"plan_token":reviewed["plan_token"],"expected_revision":revision})).unwrap_err().to_string();
        assert!(error.contains(&footprint) && error.contains("pad 1"), "{error}");
        assert!(Arc::ptr_eq(&snapshot, &session.snapshot().unwrap()));
        assert_eq!(session.revision(), revision);
    };

    assign(&mut session, 2, json!({"1":"2","2":"1"}));
    assert_blocked(&mut session);

    assign(&mut session, 2, mapping.clone());
    let reviewed = plan(&mut session);
    assert_eq!(reviewed["can_apply"], true);
    assert_eq!(reviewed["changes"]["blockers"], json!([]));
    let before_apply = encode_documents(session.snapshot().unwrap()).unwrap();
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":reviewed["plan_token"]}));
    let accepted = encode_documents(session.snapshot().unwrap()).unwrap();
    let reopened = decode_documents(&accepted).unwrap();
    assert_eq!(reopened.board.footprints()[0].definition_revision, 2);
    let reopened_board = reopened.boards().next().unwrap();
    assert_eq!(reopened_board.pad_properties(&footprint, "1").unwrap().effective, &properties);
    assert_eq!(encode_documents(reopened.clone()).unwrap(), accepted);
    session.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before_apply);
    session.apply("edit.redo", &Value::Null).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), accepted);

    assign(&mut session, 3, mapping);
    assert_blocked(&mut session);
}

/// KiCad power markers still name their nets but only physical parts need packages.
#[test]
fn imported_power_symbols_do_not_need_board_packages() {
    let text = include_str!("../../../../../kicad/tests/fixtures/divider-kicad10.kicad_sch");
    let imported = crate::kicad_import::import(text, "Divider").unwrap();
    let mut session = Session::default();
    session.open_snapshot(imported.project);
    edit(&mut session, crate::board::identity::CREATE_BOARD, json!({"name":"Board"}));

    let components = &session.project().unwrap().components;
    let physical: BTreeSet<_> =
        components.iter().filter(|(_, part)| !part.reference().starts_with("#PWR")).map(|(&id, part)| (id, part.reference().to_owned())).collect();
    assert_eq!(physical.iter().map(|(_, name)| name.as_str()).collect::<BTreeSet<_>>(), BTreeSet::from(["R1", "R2", "U1"]));
    assert_eq!(components.len(), 5);
    for part in components.values() {
        let power = part.reference().starts_with("#PWR");
        assert_eq!(part.metadata.attributes.exclude_from_board, power);
        assert_eq!(part.metadata.attributes.exclude_from_bom, power);
    }

    let preview = plan(&mut session);
    let blockers = preview["changes"]["blockers"].as_array().unwrap();
    assert_eq!(blockers.len(), 3);
    for (id, _) in &physical {
        assert!(blockers.contains(&json!({"component":id,"kind":"missing_package"})));
    }
    let gnd = preview["changes"]["added_nets"].as_array().unwrap().iter().find(|net| net["display_name"] == "GND").unwrap();
    let (r2, _) = physical.iter().find(|(_, name)| name == "R2").unwrap();
    assert_eq!(gnd["terminals"], json!([{"component":r2,"terminal":"2"}]));
}

#[test]
fn an_imported_pinless_component_can_complete_the_first_board_update() {
    let fixture = r#"(kicad_sch (version 20231120)
        (lib_symbols (symbol "L:Marker" (property "Reference" "FID")
            (symbol "Marker_1_1" (circle (center 0 0) (radius 1)))))
        (symbol (lib_id "L:Marker") (at 20 20 0) (unit 1) (property "Reference" "FID1")))"#;
    let imported = crate::kicad_import::import(fixture, "Pinless board update").unwrap();
    let mut session = Session::default();
    session.open_snapshot(imported.project);
    edit(&mut session, crate::board::identity::CREATE_BOARD, json!({"name":"Board"}));
    let id = *session.project().unwrap().components.keys().next().unwrap();
    assert!(session.project().unwrap().components[&id].definition.pins().is_empty());

    let missing = plan(&mut session);
    assert_eq!(missing["can_apply"], false);
    assert_eq!(missing["changes"]["blockers"].as_array().unwrap().len(), 1);
    assert_eq!(missing["changes"]["components"].as_array().unwrap().len(), 1);

    // Use an existing package to exercise explicit unconnected copper on a pinless part.
    let mut assignment = json!({
        "component":format!("component-{id}"), "library":"basic-components",
        "definition":"resistor-0402", "definition_revision":4, "mapping":{},
        "expected_revision":session.revision()
    });
    let error = session.apply(ASSIGN_FOOTPRINT, &assignment).unwrap_err();
    assert!(error.to_string().contains("missing pads 1, 2"), "{error}");
    assignment["unconnected_pads"] = json!(["1", "2"]);
    edit(&mut session, ASSIGN_FOOTPRINT, assignment);
    let reviewed = plan(&mut session);
    assert_eq!(reviewed["can_apply"], true);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":reviewed["plan_token"]}));
    edit(&mut session, PLACE_ASSIGNED_FOOTPRINT, json!({"component":format!("component-{id}"),"x_nm":0,"y_nm":0}));

    let reopened = decode_packed(&encode_packed(session.snapshot().unwrap()).unwrap()).unwrap().project;
    let baseline = reopened.board.baseline.as_deref().unwrap();
    assert!(baseline.components[&id].terminals.is_empty());
    assert!(baseline.nets.is_empty());
    let [footprint] = reopened.board.footprints() else { panic!("expected one placed footprint") };
    assert_eq!(footprint.component, id);
    assert_eq!(footprint.unconnected_pads, ["1", "2"]);
    assert!(footprint.mapping.as_ref().unwrap().is_empty());

    session.open_snapshot(reopened);
    let reopened = plan(&mut session);
    assert_eq!(reopened["can_apply"], true);
    assert_eq!(reopened["changes"]["components"], json!([]));
}

/// Stage new board members as ordinary schematic placements and package choices.
fn stage_parts(session: &mut Session, count: u64, assign: bool) -> Vec<u64> {
    let package = crate::board::definition::basic_components("resistor-0402").unwrap();
    (0..count)
        .map(|index| {
            edit(session, PLACE_RESISTOR, json!({"x_nm":20_000_000 + index * 10_000_000,"y_nm":0,"connect_pins":false}));
            let id = *session.project().unwrap().components.last_key_value().unwrap().0;
            if assign {
                edit(
                    session,
                    ASSIGN_FOOTPRINT,
                    json!({"component":format!("component-{id}"),"library":package.library,
                    "definition":package.id,"definition_revision":package.revision,"mapping":{"1":"1","2":"2"}}),
                );
            }
            id
        })
        .collect()
}

/// Keep a deferred addition across two selective accepts, then introduce a new change.
#[test]
fn compare_outstanding_agrees_with_mixed_revision_update() {
    let mut session = initialized();
    let ids = stage_parts(&mut session, 5, true);
    let first = plan(&mut session);
    let choices = &first["change_choices"];
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":first["plan_token"],"exclude_changes":[choices[2]["id"],choices[4]["id"]]}));
    edit(&mut session, PLACE_RESISTOR, json!({"x_nm":100_000_000,"y_nm":0}));
    let second = plan(&mut session);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":second["plan_token"],"exclude_changes":[second["change_choices"][0]["id"]]}));
    edit(&mut session, PLACE_RESISTOR, json!({"x_nm":120_000_000,"y_nm":0}));
    let expected = plan(&mut session);
    let before = session.snapshot().unwrap();
    let comparison = crate::board::diff::design::outstanding(&before, before.board_target().unwrap()).unwrap();
    assert_eq!(json!(comparison.changes), expected["changes"]);
    assert_eq!(comparison.changes.components.len(), 3);
    assert_eq!(comparison.changes.components[0].component(), ids[2]);
    assert_eq!(comparison.changes.blockers.len(), 2);
    assert_eq!(session.board_update_report().unwrap(), expected);
    assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
}

/// Leave one of five independent changes pending across save/reopen, with exactly one undo step.
#[test]
fn selective_apply_leaves_one_of_five_pending() {
    let mut session = initialized();
    let ids = stage_parts(&mut session, 5, true);
    let report = plan(&mut session);
    let choices = report["change_choices"].as_array().unwrap();
    assert_eq!(choices.len(), 5);
    let skipped = &choices[2]["id"];
    let before = encode_documents(session.snapshot().unwrap()).unwrap();
    let revision = session.revision();
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[skipped]}));
    assert_eq!(session.revision(), revision + 1);
    let accepted = session.project().unwrap().board.baseline.as_ref().unwrap();
    for (index, id) in ids.iter().enumerate() {
        assert_eq!(accepted.components.contains_key(id), index != 2);
    }
    let partial = encode_documents(session.snapshot().unwrap()).unwrap();
    session.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
    session.apply("edit.redo", &json!({})).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), partial);
    session.open_snapshot(decode_documents(&partial).unwrap());
    let residual = plan(&mut session);
    assert_eq!(residual["changes"]["components"], json!([{"kind":"added","component":ids[2]}]));
    assert_eq!(residual["change_choices"].as_array().unwrap().len(), 1);
    assert_eq!(residual["can_apply"], true);
}

/// JSON Schema integer IDs can arrive as whole-number floats in both commands.
#[test]
fn selective_apply_accepts_integral_floats_and_applies_two_of_five() {
    let mut session = initialized();
    let ids = stage_parts(&mut session, 5, true);
    let report = plan(&mut session);
    let choice = |index: usize| report["change_choices"][index]["id"].as_f64().unwrap();
    let params = json!({"expected_revision":session.revision(),"exclude_changes":[choice(0),choice(2)]});
    let subset = session.execute(PREVIEW_UPDATE, &params).unwrap();
    let token = &subset["board_update_preview"]["plan_token"];
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":token,"exclude_changes":[choice(4)]}));
    let accepted = session.project().unwrap().board.baseline.as_ref().unwrap();
    for (index, id) in ids.iter().enumerate() {
        assert_eq!(accepted.components.contains_key(id), matches!(index, 1 | 3));
    }
    let pending = plan(&mut session);
    let expected = [0, 2, 4].map(|i| json!({"kind":"added","component":ids[i]}));
    assert_eq!(pending["changes"]["components"], json!(expected));
}

/// Reject invalid and replaced selections without touching history; excluding all is a no-op.
#[test]
fn selective_apply_validates_ids_and_preserves_noop_bytes() {
    let mut session = initialized();
    stage_parts(&mut session, 1, true);
    let old = plan(&mut session);
    let report = plan(&mut session);
    let id = &report["change_choices"][0]["id"];
    let revision = session.revision();
    let snapshot = session.snapshot().unwrap();
    for (token, excluded, reason) in [
        (&old["plan_token"], json!([id]), "unknown or replaced board update preview"),
        (&report["plan_token"], json!([id, id]), "unique positive board update change IDs"),
        (&report["plan_token"], json!([1, 1.0]), "unique positive board update change IDs"),
        (&report["plan_token"], json!([1.5]), "unique positive board update change IDs"),
        (&report["plan_token"], json!([0.0]), "unique positive board update change IDs"),
        (&report["plan_token"], json!([4294967296.0]), "unique positive board update change IDs"),
        (&report["plan_token"], json!([2]), "must belong to the current board update preview"),
    ] {
        let error = session.apply(APPLY_UPDATE, &json!({"plan_token":token,"exclude_changes":excluded,"expected_revision":revision})).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert_eq!(session.board_update_report().unwrap(), report);
        assert!(Arc::ptr_eq(&session.snapshot().unwrap(), &snapshot));
    }
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[id]}));
    assert!(Arc::ptr_eq(&session.snapshot().unwrap(), &snapshot));
    assert_eq!(session.revision(), revision);
    assert!(session.cached_board_update().is_none());
}

/// Reject duplicate excluded change IDs at parameter validation before checking cached previews.
#[test]
fn selective_apply_rejects_duplicate_exclude_changes_without_cached_plan() {
    let mut session = initialized();
    let revision = session.revision();
    let snapshot = session.snapshot().unwrap();
    assert!(session.cached_board_update().is_none());
    let token = crate::fresh_id().unwrap().to_string();
    let error = session.apply(APPLY_UPDATE, &json!({"plan_token":token,"exclude_changes":[1, 1],"expected_revision":revision})).unwrap_err();
    assert!(matches!(error, CommandError::InvalidParams(_)), "{error:?}");
    assert!(error.to_string().contains("unique positive board update change IDs"), "{error}");
    assert_eq!(session.revision(), revision);
    assert!(Arc::ptr_eq(&session.snapshot().unwrap(), &snapshot));
}

/// Skip a missing-package group and its connected change, but accept independent work.
#[test]
fn selective_apply_skips_blocked_connection_group_and_keeps_pending_intent() {
    let mut session = initialized();
    let blocked = stage_parts(&mut session, 1, false)[0];
    let independent = stage_parts(&mut session, 1, true)[0];
    let symbols = &session.project().unwrap().symbols;
    let (first, third) = (symbols[0].id(), symbols[2].id());
    edit(&mut session, CONNECT_PINS, json!({"from":{"symbol":first,"terminal":"1"},"to":{"symbol":third,"terminal":"2"}}));
    let report = plan(&mut session);
    let choices = &report["change_choices"];
    assert_eq!(choices[0]["id"], choices[2]["id"]);
    assert_eq!(choices[2]["blocked_by"], blocked);
    assert_eq!(report["can_apply"], false);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[]}));
    let baseline = session.project().unwrap().board.baseline.as_ref().unwrap();
    assert!(baseline.components.contains_key(&independent));
    assert!(!baseline.components.contains_key(&blocked));
    assert!(baseline.nets.is_empty());
    let residual = plan(&mut session);
    assert_eq!(residual["changes"]["components"], json!([{"kind":"added","component":blocked}]));
    assert_eq!(residual["changes"]["added_nets"].as_array().unwrap().len(), 1);
}

/// A blocked preview applies only its unblocked changes when Preview or Apply names
/// `exclude_changes`, even as `[]`. Omitted on both calls, Apply refuses and changes nothing.
/// Apply reports whether the board is complete and how many changes remain.
#[test]
fn blocked_preview_needs_exclude_changes_on_preview_or_apply_for_a_partial_update() {
    let package = crate::board::definition::basic_components("resistor-0402").unwrap();
    for (on_preview, on_apply) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut session = initialized();
        let blocked = stage_parts(&mut session, 1, false)[0];
        let ready = stage_parts(&mut session, 2, true);
        let revision = session.revision();
        let mut params = json!({"expected_revision":revision});
        if on_preview {
            params["exclude_changes"] = json!([]);
        }
        let report = session.execute(PREVIEW_UPDATE, &params).unwrap()["board_update_preview"].clone();
        assert_eq!(report["can_apply"], false);
        assert_eq!(report["changes"]["blockers"], json!([{"kind":"missing_package","component":blocked}]));
        let choices = report["change_choices"].as_array().unwrap();
        assert_eq!(choices.len(), 3);
        assert_eq!(choices[0]["blocked_by"], blocked);
        assert!(choices[1]["blocked_by"].is_null() && choices[2]["blocked_by"].is_null());

        let mut apply = json!({"plan_token":report["plan_token"],"expected_revision":revision});
        if on_apply {
            apply["exclude_changes"] = json!([]);
        }
        if !on_preview && !on_apply {
            let before = encode_documents(session.snapshot().unwrap()).unwrap();
            let snapshot = session.snapshot().unwrap();
            for inspect in [true, false] {
                let refusal = if inspect {
                    session.execute(APPLY_UPDATE, &apply).unwrap_err()
                } else {
                    session.execute_without_inspection(APPLY_UPDATE, &apply).unwrap_err()
                };
                assert!(matches!(refusal, CommandError::Unavailable(_)), "{refusal:?}");
                let message = refusal.to_string();
                assert!(message.contains("package blockers") && message.contains("exclude_changes"), "{message}");
                assert!(Arc::ptr_eq(&snapshot, &session.snapshot().unwrap()));
                assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
                assert_eq!(session.revision(), revision);
                assert_eq!(session.board_update_report().unwrap(), report);
            }
            // The refusal keeps the token, so the caller can still opt in with an empty list.
            apply["exclude_changes"] = json!([]);
        }
        let reply = session.execute(APPLY_UPDATE, &apply).unwrap();
        assert_eq!(session.revision(), revision + 1);
        assert_eq!(reply["revision"], revision + 1);
        assert_eq!(reply["board_update_result"], json!({"complete":false,"remaining_changes":1}));
        let baseline = session.project().unwrap().board.baseline.as_ref().unwrap();
        assert!(!baseline.components.contains_key(&blocked));
        assert!(ready.iter().all(|id| baseline.components.contains_key(id)));
        let residual = plan(&mut session);
        assert_eq!(residual["changes"]["components"], json!([{"kind":"added","component":blocked}]));
        assert_eq!(residual["change_choices"].as_array().unwrap().len(), 1);

        // Once the blocker is resolved, a token-only Apply completes the update.
        edit(
            &mut session,
            ASSIGN_FOOTPRINT,
            json!({"component":format!("component-{blocked}"),"library":package.library,
                "definition":package.id,"definition_revision":package.revision,"mapping":{"1":"1","2":"2"}}),
        );
        let ready = plan(&mut session);
        assert_eq!(ready["can_apply"], true);
        let params = json!({"plan_token":ready["plan_token"],"expected_revision":session.revision()});
        let reply = session.execute_without_inspection(APPLY_UPDATE, &params).unwrap();
        assert_eq!(reply["revision"], session.revision());
        assert_eq!(reply["board_update_result"], json!({"complete":true,"remaining_changes":0}));
        assert!(plan(&mut session)["change_choices"].as_array().unwrap().is_empty());
    }
}

/// Exclusions bound to the preview token stay deferred whether Apply omits the list,
/// passes `[]` or defers more; the reply counts every change left pending.
#[test]
fn blocked_preview_keeps_token_exclusions_and_reports_remaining_changes() {
    for apply_list in [None, Some(false), Some(true)] {
        let mut session = initialized();
        let blocked = stage_parts(&mut session, 1, false)[0];
        let ready = stage_parts(&mut session, 3, true);
        let full = plan(&mut session);
        let (deferred, more) = (full["change_choices"][1]["id"].clone(), full["change_choices"][2]["id"].clone());
        let revision = session.revision();
        let subset = session.execute(PREVIEW_UPDATE, &json!({"expected_revision":revision,"exclude_changes":[deferred]})).unwrap();
        let mut apply = json!({"plan_token":subset["board_update_preview"]["plan_token"],"expected_revision":revision});
        if let Some(narrow) = apply_list {
            apply["exclude_changes"] = if narrow { json!([more]) } else { json!([]) };
        }
        let reply = session.execute_without_inspection(APPLY_UPDATE, &apply).unwrap();
        let narrowed = apply_list == Some(true);
        let remaining = if narrowed { 3 } else { 2 };
        assert_eq!(reply["revision"], revision + 1);
        assert_eq!(reply["board_update_result"], json!({"complete":false,"remaining_changes":remaining}));
        let baseline = session.project().unwrap().board.baseline.as_ref().unwrap();
        assert!(!baseline.components.contains_key(&blocked));
        assert!(!baseline.components.contains_key(&ready[0]));
        assert_eq!(baseline.components.contains_key(&ready[1]), !narrowed);
        assert!(baseline.components.contains_key(&ready[2]));
        assert_eq!(plan(&mut session)["change_choices"].as_array().unwrap().len(), remaining);
    }
}

/// Build a large, valid board input without incurring thousands of fixture-only edit heals.
fn large_board(component_count: usize) -> Session {
    let mut session = super::super::tests::fixture();
    let mut project = session.project().unwrap().clone();
    let prototype = project.symbols[0].clone();
    let part = project.components[&prototype.component].clone();
    let package = project.board.assignments[&prototype.component].clone();
    for index in 2..component_count {
        let id = 10_000 + index as u64;
        let mut instance = part.clone();
        instance.ordinal = id;
        instance.reference_number = index + 1;
        instance.reference = format!("R{}", index + 1);
        Arc::make_mut(&mut project.components).insert(id, instance);
        Arc::make_mut(&mut project.units).insert((id, prototype.unit.clone()), id);
        let mut symbol = prototype.clone();
        symbol.ordinal = id;
        symbol.component = id;
        symbol.position = crate::Point { x_nm: (index % 64) as i64 * 10_000_000, y_nm: (4 + index / 64) as i64 * 10_000_000 };
        Arc::make_mut(&mut project.sheet_mut().symbols).push(symbol);
        let mut assignment = package.clone();
        assignment.component = id;
        Arc::make_mut(&mut project.board).assignments.insert(id, assignment);
    }
    project.sheet_mut().connectivity = Arc::default();
    session.open_snapshot(Arc::new(project));
    edit(&mut session, INITIALIZE_UPDATE_BASELINE, json!({}));
    session
}

/// Selective Apply does one full baseline encode, independent of the number of accepted parts.
#[test]
fn selective_apply_encodes_large_baseline_once() {
    use super::super::BASELINE_ENCODE_CALLS;

    const PARTS: usize = 1024;
    let mut session = large_board(PARTS);
    let symbols = &session.project().unwrap().symbols;
    let pairs = [(symbols[0].id(), symbols[1].id()), (symbols[2].id(), symbols[3].id())];
    for (from, to) in pairs {
        edit(&mut session, CONNECT_PINS, json!({"from":{"symbol":from,"terminal":"1"},"to":{"symbol":to,"terminal":"1"}}));
    }
    let report = plan(&mut session);
    let preview = session.cached_board_update().unwrap();
    assert!(preview.changes.components.is_empty() && preview.changes.removed_nets.is_empty() && preview.changes.blockers.is_empty());
    assert_eq!(preview.changes.added_nets.len(), 2);
    assert_ne!(preview.change_choices[0].id, preview.change_choices[1].id);
    let excluded = preview.change_choices[1].id;
    let accepted = preview.changes.added_nets[0].clone();
    let pending = preview.changes.added_nets[1].clone();
    BASELINE_ENCODE_CALLS.set(0);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[excluded]}));
    assert_eq!(BASELINE_ENCODE_CALLS.get(), 1);

    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    session.open_snapshot(decode_documents(&saved).unwrap());
    let baseline = session.project().unwrap().board.baseline.as_ref().unwrap();
    assert_eq!(baseline.components.len(), PARTS);
    assert_eq!(baseline.nets, [accepted]);
    plan(&mut session);
    assert_eq!(session.cached_board_update().unwrap().changes.added_nets, [pending]);
}

/// Deferring a removal while accepting a new part at the baseline component cap refuses
/// atomically in both subset preview and direct Apply; accepting both (or removing first) succeeds.
#[test]
fn selective_apply_refuses_baseline_over_component_limit() {
    let mut session = large_board(crate::MAX_SYMBOLS);
    assert_eq!(session.project().unwrap().board.baseline.as_ref().unwrap().components.len(), crate::MAX_SYMBOLS);
    let removed_symbol = session.project().unwrap().symbols[2].id();
    let removed = session.project().unwrap().symbols[2].component;
    assert!(!session.project().unwrap().board.by_component.contains_key(&removed));
    edit(&mut session, DELETE_SYMBOL, json!({"symbol":removed_symbol}));
    let added = stage_parts(&mut session, 1, true)[0];
    assert_eq!(session.project().unwrap().components.len(), crate::MAX_SYMBOLS);

    let report = plan(&mut session);
    let preview = session.cached_board_update().unwrap();
    assert!(preview.changes.blockers.is_empty());
    assert_eq!(preview.changes.components.len(), 2);
    let add_row = preview.changes.components.iter().position(|change| *change == ComponentChange::Added { component: added }).unwrap();
    let remove_row = preview.changes.components.iter().position(|change| *change == ComponentChange::Removed { component: removed }).unwrap();
    let add_choice = preview.change_choices[add_row].id;
    let remove_choice = preview.change_choices[remove_row].id;
    assert_ne!(add_choice, remove_choice);

    let snapshot = session.snapshot().unwrap();
    let revision = session.revision();
    let before = encode_documents(snapshot.clone()).unwrap();

    let preview_error = session.execute(PREVIEW_UPDATE, &json!({"expected_revision":revision,"exclude_changes":[remove_choice]})).unwrap_err();
    assert!(matches!(preview_error, CommandError::InvalidParams(_)), "{preview_error:?}");
    let expected_message = preview_error.to_string();
    assert!(expected_message.contains("4097 parts") && expected_message.contains("4096 limit"), "{expected_message}");
    assert!(expected_message.contains("pending part removal") && expected_message.contains("part addition"), "{expected_message}");
    assert_eq!(session.revision(), revision);
    assert!(Arc::ptr_eq(&snapshot, &session.snapshot().unwrap()));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
    assert_eq!(session.board_update_report().unwrap(), report);

    let apply_error = session
        .apply(APPLY_UPDATE, &json!({"plan_token":report["plan_token"],"exclude_changes":[remove_choice],"expected_revision":revision}))
        .unwrap_err();
    assert!(matches!(apply_error, CommandError::InvalidParams(_)), "{apply_error:?}");
    assert_eq!(apply_error.to_string(), expected_message);
    assert_eq!(session.revision(), revision);
    assert!(Arc::ptr_eq(&snapshot, &session.snapshot().unwrap()));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
    assert_eq!(session.board_update_report().unwrap(), report);

    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"]}));
    assert_eq!(session.revision(), revision + 1);
    let accepted = session.project().unwrap().board.baseline.as_ref().unwrap();
    assert_eq!(accepted.components.len(), crate::MAX_SYMBOLS);
    assert!(accepted.components.contains_key(&added));
    assert!(!accepted.components.contains_key(&removed));
    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(reopened.board.baseline.as_ref().unwrap().components.len(), crate::MAX_SYMBOLS);
    let _ = plan(&mut session);
    assert!(session.cached_board_update().unwrap().changes.is_noop());

    // Deferring only the addition stays within the limit, and applying the addition afterward succeeds.
    session.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
    let refreshed = plan(&mut session);
    let preview = session.cached_board_update().unwrap();
    let add_row = preview.changes.components.iter().position(|change| *change == ComponentChange::Added { component: added }).unwrap();
    let add_choice = preview.change_choices[add_row].id;
    let subset = session.execute(PREVIEW_UPDATE, &json!({"expected_revision":session.revision(),"exclude_changes":[add_choice]})).unwrap();
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":subset["board_update_preview"]["plan_token"]}));
    let reduced = session.project().unwrap().board.baseline.as_ref().unwrap();
    assert_eq!(reduced.components.len(), crate::MAX_SYMBOLS - 1);
    assert!(!reduced.components.contains_key(&removed));
    assert!(!reduced.components.contains_key(&added));
    let remaining = plan(&mut session);
    assert_eq!(remaining["changes"]["components"], json!([{"kind":"added","component":added}]));
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":remaining["plan_token"]}));
    let final_baseline = session.project().unwrap().board.baseline.as_ref().unwrap();
    assert_eq!(final_baseline.components.len(), crate::MAX_SYMBOLS);
    assert!(final_baseline.components.contains_key(&added));
    assert!(!final_baseline.components.contains_key(&removed));
    assert_ne!(refreshed["plan_token"], remaining["plan_token"]);
    let _ = plan(&mut session);
    assert!(session.cached_board_update().unwrap().changes.is_noop());
}

/// A checked locked removal refuses the whole selective Apply by name; excluding it lets
/// unrelated unblocked changes apply and leaves the locked placement pending removal.
#[test]
fn selective_apply_protects_locked_footprint_and_accepts_independent_change() {
    let mut session = initialized();
    let mut snapshot = session.project().unwrap().clone();
    let footprint = &mut Arc::make_mut(&mut snapshot.board).footprints[0];
    footprint.locked = true;
    let (part, id) = (footprint.component, footprint.id);
    let symbol = snapshot.symbols[0].id();
    let bytes = encode_documents(Arc::new(snapshot)).unwrap();
    session.open_snapshot(decode_documents(&bytes).unwrap());
    edit(&mut session, DELETE_SYMBOL, json!({"symbol":symbol}));
    let independent = stage_parts(&mut session, 1, true)[0];
    edit(&mut session, PLACE_RESISTOR, json!({"x_nm":30_000_000,"y_nm":0}));
    let missing = *session.project().unwrap().components.last_key_value().unwrap().0;
    let report = plan(&mut session);
    assert_eq!(report["changes"]["blockers"], json!([{"kind":"missing_package","component":missing}]));
    let revision = session.revision();
    let before = session.snapshot().unwrap();
    // Without exclude_changes on either call, the missing package keeps the update all-or-nothing.
    let refusal = session.apply(APPLY_UPDATE, &json!({"plan_token":report["plan_token"],"expected_revision":revision})).unwrap_err();
    assert!(matches!(refusal, CommandError::Unavailable(_)), "{refusal:?}");
    let message = refusal.to_string();
    assert!(message.contains("package blockers") && message.contains("exclude_changes"), "{message}");
    assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
    assert_eq!(session.revision(), revision);
    let params = json!({"plan_token":report["plan_token"],"expected_revision":revision,"exclude_changes":[]});
    let refusal = session.apply(APPLY_UPDATE, &params).unwrap_err();
    assert!(matches!(&refusal, CommandError::InvalidParams(message) if message.contains(&format!("footprint-{id}"))), "{refusal}");
    assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
    assert_eq!(session.revision(), revision);
    let components = report["changes"]["components"].as_array().unwrap();
    let removal = components.iter().position(|change| change == &json!({"kind":"removed","component":part})).unwrap();
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[report["change_choices"][removal]["id"]]}));
    let project = session.project().unwrap();
    assert!(project.board.footprints().iter().any(|footprint| footprint.id == id && footprint.locked));
    assert!(project.board.baseline.as_ref().unwrap().components.contains_key(&independent));
    assert_eq!(plan(&mut session)["changes"]["components"], json!([{"kind":"added","component":missing},{"kind":"removed","component":part}]));
}

/// A checked package replacement applies to a locked placement and keeps its lock.
#[test]
fn selective_apply_replaces_a_locked_package_and_keeps_the_lock() {
    let mut session = initialized();
    let mut snapshot = session.project().unwrap().clone();
    let footprint = &mut Arc::make_mut(&mut snapshot.board).footprints[0];
    footprint.locked = true;
    let original = footprint.clone();
    session.open_snapshot(Arc::new(snapshot));
    let package = crate::board::definition::basic_components("resistor-0603").unwrap();
    edit(
        &mut session,
        ASSIGN_FOOTPRINT,
        json!({"component":format!("component-{}",original.component),"library":package.library,
            "definition":package.id,"definition_revision":package.revision,"mapping":{"1":"1","2":"2"}}),
    );
    let report = plan(&mut session);
    assert!(report["changes"]["blockers"].as_array().unwrap().is_empty());
    assert!(report["change_choices"][0]["blocked_by"].is_null());
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[]}));
    let replaced = session.project().unwrap().board.footprints().iter().find(|footprint| footprint.id == original.id).unwrap().clone();
    assert!(replaced.locked);
    assert_eq!(replaced.definition, package.id);
    assert_eq!((replaced.x_nm, replaced.y_nm), (original.x_nm, original.y_nm));
}

/// Selective Apply ignores board-only footprints during predecessor validation and lock checks.
#[test]
fn selective_apply_preserves_locked_board_only_footprint() {
    let mut session = initialized();
    let mut snapshot = session.project().unwrap().clone();
    let package = crate::board::definition::basic_components("resistor-0402").unwrap();
    let board_only_id = snapshot.board.footprints().iter().map(|footprint| footprint.id).max().unwrap_or(0) + 1;
    let mut board_only = crate::board::Footprint::new(board_only_id, 0, 1, crate::board::Point { x_nm: 15_000_000, y_nm: 15_000_000 });
    board_only.board_reference = Some("H1".into());
    board_only.library = Some(package.library.clone());
    board_only.definition = package.id.clone();
    board_only.definition_revision = package.revision;
    board_only.mapping = Some(BTreeMap::new());
    board_only.unconnected_pads = package.pads.iter().map(|pad| pad.number.clone()).collect();
    board_only.pin_1_pad = 0;
    board_only.locked = true;
    {
        let board = Arc::make_mut(&mut snapshot.board);
        board.definitions.insert(package.key(), package);
        board.append_saved(board_only).unwrap();
    }
    snapshot.numeric_id_high_water = Some(snapshot.allocation_high_water());
    let bytes = encode_documents(Arc::new(snapshot)).unwrap();
    session.open_snapshot(decode_documents(&bytes).unwrap());

    let added = stage_parts(&mut session, 2, true);
    let report = plan(&mut session);
    let components = report["changes"]["components"].as_array().unwrap();
    let skipped = components.iter().position(|change| change == &json!({"kind":"added","component":added[1]})).unwrap();
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[report["change_choices"][skipped]["id"]]}));

    let project = session.snapshot().unwrap();
    let kept = project.board.footprints().iter().find(|footprint| footprint.id == board_only_id).unwrap();
    assert_eq!(kept.board_reference.as_deref(), Some("H1"));
    assert!(kept.locked);
    assert!(project.board.baseline.as_ref().unwrap().components.contains_key(&added[0]));
    assert!(!project.board.baseline.as_ref().unwrap().components.contains_key(&added[1]));
    let roundtrip = decode_documents(&encode_documents(project).unwrap()).unwrap();
    assert!(roundtrip.board.footprints().iter().any(|footprint| footprint.id == board_only_id && footprint.board_reference.as_deref() == Some("H1")));
}

/// Incompatible placed-pad overrides block only the affected package replacement.
#[test]
fn selective_apply_respects_pad_overrides_on_package_replacement() {
    let mut session = initialized();
    let mut snapshot = session.project().unwrap().clone();
    let (target_component, target_id, pad_number) = {
        let board = Arc::make_mut(&mut snapshot.board);
        let footprint = &mut board.footprints[0];
        let def = board.definitions[&footprint.key().unwrap()].clone();
        let mut pad = def.pads[0].clone();
        pad.width_nm += 100_000;
        let pad_number = pad.number.clone();
        footprint.pad_overrides.insert(pad_number.clone(), pad);
        board.pad_override_format = true;
        (footprint.component, footprint.id, pad_number)
    };
    let bytes = encode_documents(Arc::new(snapshot)).unwrap();
    session.open_snapshot(decode_documents(&bytes).unwrap());

    let package = crate::board::definition::basic_components("resistor-0603").unwrap();
    edit(
        &mut session,
        ASSIGN_FOOTPRINT,
        json!({"component":format!("component-{target_component}"),"library":package.library,
            "definition":package.id,"definition_revision":package.revision,"mapping":{"1":"1","2":"2"}}),
    );
    let added = stage_parts(&mut session, 1, true)[0];
    let report = plan(&mut session);
    let expected_blockers = json!([{"kind":"pad_override_conflict","component":target_component,"footprint":target_id,"pads":[pad_number]}]);
    assert_eq!(report["can_apply"], false);
    assert_eq!(report["changes"]["blockers"], expected_blockers);
    let components = report["changes"]["components"].as_array().unwrap();
    let replacement = components.iter().position(|change| change == &json!({"kind":"package","component":target_component})).unwrap();
    assert_eq!(report["change_choices"][replacement]["blocked_by"], target_component);

    let revision = session.revision();
    let footprint = format!("footprint-{target_id}");
    let pad = format!("pad {pad_number}");
    // A token-only Apply of a blocked preview keeps the existing all-or-nothing refusal.
    let unchanged = session.snapshot().unwrap();
    let refusal = session.apply(APPLY_UPDATE, &json!({"plan_token":report["plan_token"],"expected_revision":revision})).unwrap_err();
    assert!(matches!(refusal, CommandError::Unavailable(_)), "{refusal:?}");
    let message = refusal.to_string();
    assert!(message.contains(&footprint) && message.contains(&pad) && message.contains("exclude_changes"), "{message}");
    assert!(Arc::ptr_eq(&unchanged, &session.snapshot().unwrap()));
    assert_eq!(session.revision(), revision);
    assert_eq!(session.board_update_report().unwrap(), report);
    // An explicit empty list opts in to the unblocked addition with the same token.
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[]}));
    assert_eq!(session.revision(), revision + 1);

    let project = session.project().unwrap();
    let kept = project.board.footprints().iter().find(|footprint| footprint.id == target_id).unwrap();
    assert!(!kept.pad_overrides.is_empty());
    assert!(project.board.baseline.as_ref().unwrap().components.contains_key(&added));
    let remaining = plan(&mut session);
    assert_eq!(remaining["changes"]["components"], json!([{"kind":"package","component":target_component}]));
    assert_eq!(remaining["changes"]["blockers"], expected_blockers);
    let before = session.snapshot().unwrap();
    let params = json!({"plan_token":remaining["plan_token"],"expected_revision":session.revision(),"exclude_changes":[]});
    let refusal = session.apply(APPLY_UPDATE, &params).unwrap_err();
    assert!(matches!(&refusal, CommandError::Unavailable(message) if message.contains(&footprint) && message.contains(&pad)), "{refusal}");
    assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
    assert_eq!(session.revision(), revision + 1);
}

/// Reopen one or two accepted connections without their generated display names.
fn legacy_connections(two: bool) -> Session {
    let mut session = initialized();
    if two {
        stage_parts(&mut session, 2, true);
    }
    for pair in 0..if two { 2 } else { 1 } {
        let symbols = &session.project().unwrap().symbols;
        let (first, second) = (symbols[pair * 2].id(), symbols[pair * 2 + 1].id());
        edit(&mut session, CONNECT_PINS, json!({"from":{"symbol":first,"terminal":"1"},"to":{"symbol":second,"terminal":"1"}}));
    }
    let report = plan(&mut session);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"]}));
    let mut legacy = session.project().unwrap().clone();
    let baseline = Arc::make_mut(Arc::make_mut(&mut legacy.board).baseline.as_mut().unwrap());
    baseline.format = super::super::FORMAT.into();
    for net in &mut baseline.nets {
        net.display_name = None;
    }
    let bytes = encode_documents(Arc::new(legacy)).unwrap();
    session.open_snapshot(decode_documents(&bytes).unwrap());
    session
}

/// An explicit empty selection filter accepts the same promotion as an omitted filter.
#[test]
fn promotion_only_can_be_deferred_then_accepted() {
    for explicit in [false, true] {
        let mut session = legacy_connections(false);
        let revision = session.revision();
        let report = plan(&mut session);
        assert_eq!(report["changes"]["promoted_nets"].as_array().unwrap().len(), 1);
        assert_eq!(report["change_choices"].as_array().unwrap().len(), 1);
        let id = &report["change_choices"][0]["id"];
        edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[id]}));
        assert_eq!(session.revision(), revision);
        assert!(session.project().unwrap().board.baseline.as_ref().unwrap().nets[0].display_name.is_none());
        let mut params = json!({"expected_revision":revision});
        if explicit {
            params["exclude_changes"] = json!([]);
        }
        let next = session.execute(PREVIEW_UPDATE, &params).unwrap();
        let preview = &next["board_update_preview"];
        assert_eq!(preview["change_choices"], report["change_choices"]);
        params["plan_token"] = preview["plan_token"].clone();
        edit(&mut session, APPLY_UPDATE, params);
        assert_eq!(session.revision(), revision + 1);
        assert!(session.project().unwrap().board.baseline.as_ref().unwrap().nets[0].display_name.is_some());
        assert_eq!(plan(&mut session)["change_choices"], json!([]));
    }
}

/// A package change cannot implicitly change a deferred legacy name through its reference.
#[test]
fn deferred_promotion_keeps_historical_reference_across_package_change() {
    for preplan in [false, true] {
        let mut session = legacy_connections(false);
        let project = session.project().unwrap();
        let symbol = project.symbols[0].id();
        let component = project.board.footprints()[0].component;
        edit(&mut session, crate::SET_SYMBOL_FIELDS, json!({"symbol":symbol,"reference":"R9","value":"22k"}));
        let package = crate::board::definition::basic_components("resistor-0603").unwrap();
        edit(
            &mut session,
            ASSIGN_FOOTPRINT,
            json!({"component":format!("component-{component}"),"library":package.library,
                "definition":package.id,"definition_revision":package.revision,"mapping":{"1":"1","2":"2"}}),
        );
        let report = plan(&mut session);
        assert_eq!(report["changes"]["promoted_nets"][0]["from"], "R1.1");
        let skip = &report["change_choices"][1]["id"];
        if preplan {
            let subset = session.execute(PREVIEW_UPDATE, &json!({"expected_revision":session.revision(),"exclude_changes":[skip]})).unwrap();
            edit(&mut session, APPLY_UPDATE, json!({"plan_token":subset["board_update_preview"]["plan_token"]}));
        } else {
            edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[skip]}));
        }
        let bytes = encode_documents(session.snapshot().unwrap()).unwrap();
        session.open_snapshot(decode_documents(&bytes).unwrap());
        let project = session.project().unwrap();
        assert_eq!(project.components[&component].reference, "R9");
        assert_eq!(project.board.footprints()[0].definition, package.id);
        let baseline = project.board.baseline.as_ref().unwrap();
        assert!(baseline.nets[0].display_name.is_none());
        assert_eq!(baseline.net_name(0).as_deref(), Some("R1.1"));
        let next = plan(&mut session);
        assert_eq!(next["changes"]["components"], json!([]));
        assert_eq!(next["changes"]["promoted_nets"], report["changes"]["promoted_nets"]);
        edit(&mut session, APPLY_UPDATE, json!({"plan_token":next["plan_token"]}));
        assert_eq!(plan(&mut session)["change_choices"], json!([]));
    }
}

/// `exclude_changes` on Preview or Apply accepts the rename but leaves an unrelated missing
/// package pending; omitted on both calls, the blocked update is refused and nothing changes.
#[test]
fn promotion_with_independent_blocker_uses_checked_rows_by_default() {
    for (on_preview, on_apply) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut session = legacy_connections(false);
        let missing = stage_parts(&mut session, 1, false)[0];
        let revision = session.revision();
        let mut params = json!({"expected_revision":revision});
        if on_preview {
            params["exclude_changes"] = json!([]);
        }
        let preview = session.execute(PREVIEW_UPDATE, &params).unwrap();
        let report = &preview["board_update_preview"];
        assert_eq!(report["change_choices"][0]["blocked_by"], missing);
        assert_eq!(report["changes"]["promoted_nets"].as_array().unwrap().len(), 1);
        let mut params = json!({"plan_token":report["plan_token"]});
        if on_apply {
            params["exclude_changes"] = json!([]);
        }
        if !on_preview && !on_apply {
            let before = session.snapshot().unwrap();
            let refusal = session.apply(APPLY_UPDATE, &json!({"plan_token":report["plan_token"],"expected_revision":revision})).unwrap_err();
            assert!(matches!(&refusal, CommandError::Unavailable(message) if message.contains("exclude_changes")), "{refusal}");
            assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
            assert_eq!(session.revision(), revision);
            assert!(session.project().unwrap().board.baseline.as_ref().unwrap().nets[0].display_name.is_none());
            params["exclude_changes"] = json!([]);
        }
        edit(&mut session, APPLY_UPDATE, params);
        assert_eq!(session.revision(), revision + 1);
        let baseline = session.project().unwrap().board.baseline.as_ref().unwrap();
        assert!(baseline.nets[0].display_name.is_some());
        assert!(!baseline.components.contains_key(&missing));
        let next = plan(&mut session);
        assert_eq!(next["change_choices"].as_array().unwrap().len(), 1);
        assert_eq!(next["change_choices"][0]["blocked_by"], missing);
    }
}

/// Independent part changes can go ahead of a rename or wait until after it.
#[test]
fn promotion_and_part_can_be_selected_independently() {
    for (defer_promotion, filter) in [(false, None), (true, None), (true, Some(false)), (true, Some(true))] {
        let mut session = legacy_connections(false);
        let part = stage_parts(&mut session, 1, true)[0];
        let report = plan(&mut session);
        let choices = report["change_choices"].as_array().unwrap();
        assert_eq!(choices.len(), 2);
        let skip = &choices[usize::from(defer_promotion)]["id"];
        let revision = session.revision();
        let subset = session.execute(PREVIEW_UPDATE, &json!({"expected_revision":revision,"exclude_changes":[skip]})).unwrap();
        let mut params = json!({"plan_token":subset["board_update_preview"]["plan_token"]});
        if let Some(repeat) = filter {
            params["exclude_changes"] = if repeat { json!([skip]) } else { json!([]) };
        }
        edit(&mut session, APPLY_UPDATE, params);
        assert_eq!(session.revision(), revision + 1);
        let bytes = encode_documents(session.snapshot().unwrap()).unwrap();
        session.open_snapshot(decode_documents(&bytes).unwrap());
        let baseline = session.project().unwrap().board.baseline.as_ref().unwrap();
        assert_eq!(baseline.components.contains_key(&part), defer_promotion);
        assert_eq!(baseline.nets[0].display_name.is_none(), defer_promotion);
        let remaining = plan(&mut session);
        assert_eq!(remaining["change_choices"].as_array().unwrap().len(), 1);
        assert_eq!(remaining["changes"]["promoted_nets"].is_array(), defer_promotion);
    }
}

/// Further exclusions cannot restore a deferred rename, even on an empty preview target.
#[test]
fn apply_only_narrows_the_preview_selection() {
    for defer_both in [false, true] {
        let mut session = legacy_connections(false);
        let part = stage_parts(&mut session, 1, true)[0];
        let report = plan(&mut session);
        let addition = &report["change_choices"][0]["id"];
        let rename = &report["change_choices"][1]["id"];
        let excluded = if defer_both { json!([rename, addition]) } else { json!([rename]) };
        let revision = session.revision();
        let subset = session.execute(PREVIEW_UPDATE, &json!({"expected_revision":revision,"exclude_changes":excluded})).unwrap();
        let token = &subset["board_update_preview"]["plan_token"];
        edit(&mut session, APPLY_UPDATE, json!({"plan_token":token,"exclude_changes":[addition]}));
        assert_eq!(session.revision(), revision);
        assert!(session.cached_board_update().is_none());
        let bytes = encode_documents(session.snapshot().unwrap()).unwrap();
        session.open_snapshot(decode_documents(&bytes).unwrap());
        let baseline = session.project().unwrap().board.baseline.as_ref().unwrap();
        assert!(!baseline.components.contains_key(&part));
        assert!(baseline.nets[0].display_name.is_none());
        let remaining = plan(&mut session);
        assert_eq!(remaining["change_choices"], report["change_choices"]);
        assert_eq!(remaining["changes"]["promoted_nets"], report["changes"]["promoted_nets"]);
    }
}

/// A split legacy upgrade is refused by both preview and direct Apply without publication.
#[test]
fn split_promotions_are_atomic() {
    let mut session = legacy_connections(true);
    let report = plan(&mut session);
    assert_eq!(report["changes"]["promoted_nets"].as_array().unwrap().len(), 2);
    let choices = report["change_choices"].as_array().unwrap();
    assert_ne!(choices[0]["id"], choices[1]["id"]);
    let snapshot = session.snapshot().unwrap();
    let revision = session.revision();
    for choice in choices {
        let mut params = json!({"expected_revision":revision,"exclude_changes":[choice["id"]]});
        let error = session.execute(PREVIEW_UPDATE, &params).unwrap_err();
        assert!(error.to_string().contains("legacy net renames"), "{error}");
        params["plan_token"] = report["plan_token"].clone();
        let error = session.apply(APPLY_UPDATE, &params).unwrap_err();
        assert!(error.to_string().contains("legacy net renames"), "{error}");
        assert_eq!(session.revision(), revision);
        assert!(Arc::ptr_eq(&snapshot, &session.snapshot().unwrap()));
        assert_eq!(session.board_update_report().unwrap(), report);
    }
}

/// Adding a net by partial Apply on a pre-display-name baseline is refused cleanly until a full Apply upgrades it.
#[test]
fn selective_apply_refuses_adding_net_to_legacy_baseline_until_full_apply() {
    let mut session = legacy_connections(false);
    stage_parts(&mut session, 2, true);
    let symbols = &session.project().unwrap().symbols;
    let (third, fourth) = (symbols[2].id(), symbols[3].id());
    edit(&mut session, CONNECT_PINS, json!({"from":{"symbol":third,"terminal":"1"},"to":{"symbol":fourth,"terminal":"1"}}));

    let snapshot = session.snapshot().unwrap();
    let revision = session.revision();
    let before = encode_documents(snapshot.clone()).unwrap();
    let report = plan(&mut session);
    assert_eq!(report["changes"]["promoted_nets"].as_array().unwrap().len(), 1);
    let excluded = &report["change_choices"].as_array().unwrap().last().unwrap()["id"];
    let error = session.execute(PREVIEW_UPDATE, &json!({"expected_revision":revision,"exclude_changes":[excluded]})).unwrap_err();
    assert!(error.to_string().contains("legacy net renames"), "{error}");
    let error = session
        .apply(APPLY_UPDATE, &json!({"plan_token":report["plan_token"],"exclude_changes":[excluded],"expected_revision":revision}))
        .unwrap_err();
    assert!(
        error.to_string().contains("Choose all legacy net renames and replacements with new nets, or defer those rows together. Resolve blocked changes before upgrading net names."),
        "{error}"
    );
    assert_eq!(session.revision(), revision);
    assert!(Arc::ptr_eq(&session.snapshot().unwrap(), &snapshot));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
    assert_eq!(session.board_update_report().unwrap(), report);

    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"]}));
    assert_eq!(session.revision(), revision + 1);
    let upgraded = session.project().unwrap().board.baseline.as_ref().unwrap();
    assert_eq!(upgraded.nets.len(), 2);
    assert!(upgraded.nets.iter().all(|net| net.display_name.is_some()));
    session.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
}

/// A blocked choice with an added net on a legacy baseline gives the actionable resolve-first refusal.
#[test]
fn selective_apply_refuses_adding_net_to_legacy_baseline_with_blocker() {
    let mut session = initialized();
    let symbols = &session.project().unwrap().symbols;
    let (first, second) = (symbols[0].id(), symbols[1].id());
    edit(&mut session, CONNECT_PINS, json!({"from":{"symbol":first,"terminal":"1"},"to":{"symbol":second,"terminal":"1"}}));
    let report = plan(&mut session);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"]}));
    let mut legacy = session.project().unwrap().clone();
    let baseline = Arc::make_mut(Arc::make_mut(&mut legacy.board).baseline.as_mut().unwrap());
    baseline.format = super::super::FORMAT.into();
    baseline.nets[0].display_name = None;
    let bytes = encode_documents(Arc::new(legacy)).unwrap();
    session.open_snapshot(decode_documents(&bytes).unwrap());

    // An added part without a package joins the legacy net, so that net stays blocked and unnamed.
    edit(&mut session, PLACE_RESISTOR, json!({"x_nm":-40_000_000,"y_nm":-40_000_000}));
    let blocked = session.project().unwrap().symbols.last().unwrap().id();
    edit(&mut session, CONNECT_PINS, json!({"from":{"symbol":blocked,"terminal":"1"},"to":{"symbol":first,"terminal":"1"}}));
    stage_parts(&mut session, 2, true);
    let symbols = &session.project().unwrap().symbols;
    let (third, fourth) = (symbols[symbols.len() - 2].id(), symbols[symbols.len() - 1].id());
    edit(&mut session, CONNECT_PINS, json!({"from":{"symbol":third,"terminal":"1"},"to":{"symbol":fourth,"terminal":"1"}}));

    let snapshot = session.snapshot().unwrap();
    let revision = session.revision();
    let before = encode_documents(snapshot.clone()).unwrap();
    let report = plan(&mut session);
    assert_eq!(report["changes"]["blockers"].as_array().unwrap().len(), 1);
    let error =
        session.apply(APPLY_UPDATE, &json!({"plan_token":report["plan_token"],"exclude_changes":[],"expected_revision":revision})).unwrap_err();
    assert!(
        error.to_string().contains("Choose all legacy net renames and replacements with new nets, or defer those rows together. Resolve blocked changes before upgrading net names."),
        "{error}"
    );
    assert_eq!(session.revision(), revision);
    assert!(Arc::ptr_eq(&session.snapshot().unwrap(), &snapshot));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
    assert_eq!(session.board_update_report().unwrap(), report);
}

/// A format-4 singleton cannot remain originless alongside a newly accepted format-5 singleton.
#[test]
fn selective_apply_explains_mixed_legacy_singleton_origins() {
    use super::super::{DISPLAY_FORMAT, NET_ORIGIN_FORMAT};

    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    let package = crate::board::definition::basic_components("header-1x03-254").unwrap();
    let assign_multiland = |session: &mut Session, component: u64| {
        edit(
            session,
            ASSIGN_FOOTPRINT,
            json!({"component":format!("component-{component}"),"library":package.library,"definition":package.id,
                "definition_revision":package.revision,"mapping":{"1":["1","2"],"2":"3"}}),
        );
    };
    edit(&mut session, PLACE_RESISTOR, json!({"x_nm":0,"y_nm":0}));
    let old = *session.project().unwrap().components.first_key_value().unwrap().0;
    assign_multiland(&mut session, old);
    let report = plan(&mut session);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"]}));

    let mut legacy = session.project().unwrap().clone();
    let baseline = Arc::make_mut(Arc::make_mut(&mut legacy.board).baseline.as_mut().unwrap());
    assert_eq!(baseline.format, NET_ORIGIN_FORMAT);
    assert_eq!(baseline.nets.len(), 1);
    assert!(baseline.nets[0].display_name.is_some() && baseline.nets[0].needs_origin());
    baseline.format = DISPLAY_FORMAT.into();
    baseline.nets[0].origin = None;
    let saved = encode_documents(Arc::new(legacy)).unwrap();
    session.open_snapshot(decode_documents(&saved).unwrap());

    let new = stage_parts(&mut session, 1, false)[0];
    assign_multiland(&mut session, new);
    let report = plan(&mut session);
    let preview = session.cached_board_update().unwrap();
    assert_eq!(preview.changes.components.len(), 1);
    assert!(preview.changes.removed_nets.is_empty());
    assert_eq!(preview.changes.added_nets.len(), 1);
    assert!(preview.changes.blockers.is_empty());
    assert_eq!(preview.changes.promoted_nets.len(), 1);
    assert_eq!(preview.changes.promoted_nets[0].terminals[0].component, old);
    assert!(preview.changes.promoted_nets[0].records_origin.is_some());
    let added = &preview.changes.added_nets[0];
    assert_eq!(added.terminals[0].component, new);
    assert!(added.needs_origin() && added.origin.is_some() && added.display_name.is_some());
    let excluded = preview.change_choices[2].id;
    assert_ne!(excluded, preview.change_choices[1].id);

    let snapshot = session.snapshot().unwrap();
    let revision = session.revision();
    let before = encode_documents(snapshot.clone()).unwrap();
    let refusal = session
        .apply(APPLY_UPDATE, &json!({"plan_token":report["plan_token"],"exclude_changes":[excluded],"expected_revision":revision}))
        .unwrap_err();
    assert!(refusal.to_string().contains("apply the whole update once to record net origins"), "{refusal}");
    assert_eq!(session.revision(), revision);
    assert!(Arc::ptr_eq(&snapshot, &session.snapshot().unwrap()));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
    assert_eq!(session.board_update_report().unwrap(), report);

    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[]}));
    assert_eq!(session.revision(), revision + 1);
    let upgraded = session.project().unwrap().board.baseline.as_ref().unwrap();
    assert_eq!(upgraded.format, NET_ORIGIN_FORMAT);
    assert_eq!(upgraded.nets.len(), 2);
    assert!(upgraded.nets.iter().all(|net| net.origin.is_some()));
    assert!(upgraded.components.contains_key(&new));
    assert!(plan(&mut session)["change_choices"].as_array().unwrap().is_empty());
}

/// Moving pin 2 does not invalidate pin 1's pad-only net on either side of a wire edit.
#[test]
fn unrelated_mapping_and_multiland_net_replacement_are_independent() {
    for (initially_wired, defer_wire, staged) in [(false, true, false), (false, false, true), (true, false, false), (true, true, true)] {
        let mut session = initialized();
        let project = session.project().unwrap();
        let first = project.symbols[0].id();
        let second = project.symbols[1].id();
        let r1 = format!("component-{}", project.board.footprints()[0].component);
        let r2 = format!("component-{}", project.board.footprints()[1].component);
        let header = crate::board::definition::basic_components("header-1x04-254").unwrap();
        let assign = |session: &mut Session, pad: &str, unused: &str| {
            edit(
                session,
                ASSIGN_FOOTPRINT,
                json!({"component":r1,"library":header.library,"definition":header.id,"definition_revision":header.revision,
                    "mapping":{"1":["1","2"],"2":pad},"unconnected_pads":[unused]}),
            );
        };
        let connect = |session: &mut Session| {
            edit(session, CONNECT_PINS, json!({"from":{"symbol":first,"terminal":"1"},"to":{"symbol":second,"terminal":"1"}}));
        };
        assign(&mut session, "3", "4");
        if initially_wired {
            connect(&mut session);
        }
        let initial = plan(&mut session);
        edit(&mut session, APPLY_UPDATE, json!({"plan_token":initial["plan_token"]}));
        assign(&mut session, "4", "3");
        if initially_wired {
            let wires: Vec<_> = session.project().unwrap().wires().iter().map(|wire| wire.id()).collect();
            for wire in wires {
                edit(&mut session, crate::DELETE_WIRE, json!({"wire":wire}));
            }
        } else {
            connect(&mut session);
        }
        let report = plan(&mut session);
        let choices = report["change_choices"].as_array().unwrap();
        assert_eq!(choices.len(), 3);
        assert_ne!(choices[0]["id"], choices[1]["id"]);
        assert_eq!(choices[1]["id"], choices[2]["id"]);
        let skip = &choices[usize::from(defer_wire)]["id"];
        let revision = session.revision();
        if staged {
            let subset = session.execute(PREVIEW_UPDATE, &json!({"expected_revision":revision,"exclude_changes":[skip]})).unwrap();
            edit(&mut session, APPLY_UPDATE, json!({"plan_token":subset["board_update_preview"]["plan_token"]}));
        } else {
            edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[skip]}));
        }
        assert_eq!(session.revision(), revision + 1);
        let check = |project: &crate::Project, wired: bool, remapped: bool| {
            let board = project.boards().next().unwrap();
            let fp1 = board.footprints().find(|fp| fp.component == r1).unwrap();
            let fp2 = board.footprints().find(|fp| fp.component == r2).unwrap();
            let pad = |fp: &crate::board::view::FootprintView<'_>, n: &str| fp.pads.iter().find(|p| p.number == n).unwrap().net_membership;
            let shared = pad(&fp1, "1").unwrap();
            assert_eq!(pad(&fp1, "2"), Some(shared));
            assert_eq!(pad(&fp2, "1"), wired.then_some(shared));
            let footprint = &project.board.footprints()[0];
            assert_eq!(footprint.unconnected_pads, [if remapped { "3" } else { "4" }]);
        };
        check(session.project().unwrap(), initially_wired == defer_wire, defer_wire);
        let bytes = encode_documents(session.snapshot().unwrap()).unwrap();
        session.open_snapshot(decode_documents(&bytes).unwrap());
        check(session.project().unwrap(), initially_wired == defer_wire, defer_wire);
        let remaining = plan(&mut session);
        let changes = &session.cached_board_update().unwrap().changes;
        assert_eq!(changes.components.len(), usize::from(!defer_wire));
        assert_eq!(changes.removed_nets.len(), usize::from(defer_wire));
        assert_eq!(changes.added_nets.len(), usize::from(defer_wire));
        edit(&mut session, APPLY_UPDATE, json!({"plan_token":remaining["plan_token"]}));
        check(session.project().unwrap(), !initially_wired, true);
        let _ = plan(&mut session);
        assert!(session.cached_board_update().unwrap().changes.is_noop());
    }
}

/// Multi-land package replacements stay coupled with a net change whenever separating
/// them would leave a multi-land terminal without any accepted net.
#[test]
fn selective_apply_couples_multiland_package_and_net_changes_in_both_directions() {
    let mut session = initialized();
    let ids: Vec<_> = session.project().unwrap().components.keys().copied().collect();
    let (r1, r2) = (ids[0], ids[1]);
    let symbols: Vec<_> = session.project().unwrap().symbols.iter().map(|symbol| symbol.id()).collect();
    let header = crate::board::definition::basic_components("header-1x03-254").unwrap();
    let resistor = crate::board::definition::basic_components("resistor-0402").unwrap();
    let r1_addr = format!("component-{r1}");
    let r2_addr = format!("component-{r2}");
    let pad_nets = |project: &crate::Project| {
        let board = project.boards().next().unwrap();
        let fp1 = board.footprints().find(|fp| fp.component == r1_addr).unwrap();
        let fp2 = board.footprints().find(|fp| fp.component == r2_addr).unwrap();
        let pad = |fp: &crate::board::view::FootprintView<'_>, n: &str| fp.pads.iter().find(|p| p.number == n).unwrap().net_membership;
        (pad(&fp1, "1"), pad(&fp1, "2"), pad(&fp2, "1"))
    };

    // Forward case: R1 switches 1-land -> 2-land while connecting R1.1 to R2.1.
    edit(
        &mut session,
        ASSIGN_FOOTPRINT,
        json!({"component":r1_addr,"library":header.library,"definition":header.id,"definition_revision":header.revision,
            "mapping":{"1":["1","2"],"2":"3"}}),
    );
    edit(&mut session, CONNECT_PINS, json!({"from":{"symbol":symbols[0],"terminal":"1"},"to":{"symbol":symbols[1],"terminal":"1"}}));
    let r3 = stage_parts(&mut session, 1, true)[0];

    let _ = plan(&mut session);
    let preview = session.cached_board_update().unwrap();
    let r1_row = preview.changes.components.iter().position(|change| change.component() == r1).unwrap();
    let r3_row = preview.changes.components.iter().position(|change| change.component() == r3).unwrap();
    let net_row = preview.changes.components.len() + preview.changes.removed_nets.len();
    assert_eq!(preview.changes.added_nets.len(), 1);
    let coupled = preview.change_choices[r1_row].id;
    let independent = preview.change_choices[r3_row].id;
    assert_eq!(preview.change_choices[net_row].id, coupled);
    assert_ne!(coupled, independent);

    // Subset preview followed by Apply excluding the coupled choice leaves R1 untouched and applies R3.
    let subset_preview = session
        .execute(PREVIEW_UPDATE, &json!({"expected_revision":session.revision(),"exclude_changes":[coupled]}))
        .unwrap()["board_update_preview"]
        .clone();
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":subset_preview["plan_token"],"exclude_changes":[coupled]}));
    assert!(session.project().unwrap().board.baseline.as_ref().unwrap().components.contains_key(&r3));
    assert_eq!(session.project().unwrap().board.footprints()[0].definition, "resistor-0402");
    assert!(session.project().unwrap().board.baseline.as_ref().unwrap().nets.is_empty());

    // Direct exclusion on Apply: defer a new part R4 while applying the coupled multi-land + net group.
    let r4 = stage_parts(&mut session, 1, true)[0];
    let report = plan(&mut session);
    let preview = session.cached_board_update().unwrap();
    let r1_row = preview.changes.components.iter().position(|change| change.component() == r1).unwrap();
    let r4_row = preview.changes.components.iter().position(|change| change.component() == r4).unwrap();
    let net_row = preview.changes.components.len() + preview.changes.removed_nets.len();
    assert_eq!(preview.change_choices[r1_row].id, preview.change_choices[net_row].id);
    let exclude_r4 = preview.change_choices[r4_row].id;
    assert_ne!(preview.change_choices[r1_row].id, exclude_r4);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[exclude_r4]}));

    let (p1, p2, r2_p1) = pad_nets(session.project().unwrap());
    assert!(p1.is_some());
    assert_eq!(p1, p2);
    assert_eq!(p1, r2_p1);
    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(pad_nets(&reopened), (p1, p2, r2_p1));
    session.open_snapshot(reopened);

    // Inverse case: remove the wire while replacing R1 back to a single-land package.
    edit(
        &mut session,
        ASSIGN_FOOTPRINT,
        json!({"component":r1_addr,"library":resistor.library,"definition":resistor.id,"definition_revision":resistor.revision,
            "mapping":{"1":"1","2":"2"}}),
    );
    let wire_ids: Vec<_> = session.project().unwrap().wires().iter().map(|wire| wire.id()).collect();
    assert!(!wire_ids.is_empty());
    for wire in wire_ids {
        edit(&mut session, crate::DELETE_WIRE, json!({"wire":wire}));
    }

    let report = plan(&mut session);
    let preview = session.cached_board_update().unwrap();
    let r1_row = preview.changes.components.iter().position(|change| change.component() == r1).unwrap();
    let r4_row = preview.changes.components.iter().position(|change| change.component() == r4).unwrap();
    let removed_net_row = preview.changes.components.len();
    assert_eq!(preview.changes.removed_nets.len(), 1);
    assert!(preview.changes.added_nets.is_empty());
    let coupled = preview.change_choices[r1_row].id;
    assert_eq!(preview.change_choices[removed_net_row].id, coupled);
    assert_ne!(preview.change_choices[r4_row].id, coupled);

    // Direct exclusion on Apply: defer the coupled replacement + net removal while accepting R4.
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[coupled]}));
    assert!(session.project().unwrap().board.baseline.as_ref().unwrap().components.contains_key(&r4));
    let (p1, p2, r2_p1) = pad_nets(session.project().unwrap());
    assert!(p1.is_some());
    assert_eq!(p1, p2);
    assert_eq!(p1, r2_p1);
    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(pad_nets(&reopened), (p1, p2, r2_p1));
    session.open_snapshot(reopened);

    // Subset preview followed by Apply: defer the coupled group again while accepting R5.
    let r5 = stage_parts(&mut session, 1, true)[0];
    let _ = plan(&mut session);
    let preview = session.cached_board_update().unwrap();
    let r1_row = preview.changes.components.iter().position(|change| change.component() == r1).unwrap();
    let removed_net_row = preview.changes.components.len();
    let coupled = preview.change_choices[r1_row].id;
    assert_eq!(preview.change_choices[removed_net_row].id, coupled);
    let subset_preview = session
        .execute(PREVIEW_UPDATE, &json!({"expected_revision":session.revision(),"exclude_changes":[coupled]}))
        .unwrap()["board_update_preview"]
        .clone();
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":subset_preview["plan_token"],"exclude_changes":[coupled]}));
    assert!(session.project().unwrap().board.baseline.as_ref().unwrap().components.contains_key(&r5));
    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(pad_nets(&reopened), (p1, p2, r2_p1));
    session.open_snapshot(reopened);

    // Applying the remaining coupled group completes cleanly.
    let remaining = plan(&mut session);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":remaining["plan_token"]}));
    assert!(session.project().unwrap().board.baseline.as_ref().unwrap().nets.is_empty());
    let _ = plan(&mut session);
    assert!(session.cached_board_update().unwrap().changes.is_noop());
}

/// Capability authority is distinct from source incarnation and numeric revision.
#[test]
fn preview_tokens_are_ephemeral_replaced_cancelled_and_not_history() {
    let mut session = initialized();
    let before = encode_documents(session.snapshot().unwrap()).unwrap();
    let old = plan(&mut session);
    let new = plan(&mut session);
    assert_ne!(old["plan_token"], new["plan_token"]);
    assert_ne!(old["source"]["capture_id"], new["source"]["capture_id"]);
    assert_eq!(old["source"]["content_digest"], new["source"]["content_digest"]);
    assert_ne!(new["plan_token"], new["source"]["capture_id"]);
    assert!(session.apply(APPLY_UPDATE, &json!({"plan_token":old["plan_token"],"expected_revision":session.revision()})).is_err());
    assert_eq!(session.board_update_report().unwrap(), new);
    session.apply(CANCEL_UPDATE, &json!({"plan_token":new["plan_token"]})).unwrap();
    assert!(session.board_update_report().is_none());
    assert!(session.apply(APPLY_UPDATE, &json!({"plan_token":new["plan_token"],"expected_revision":session.revision()})).is_err());
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
}

/// Equal project IDs, revisions and even the same Arc do not authorize replay in
/// another independently opened session or after Undo/Redo/reopen.
#[test]
fn edits_history_reopen_and_independent_sessions_invalidate_old_capabilities() {
    let mut first = initialized();
    let snapshot = first.snapshot().unwrap();
    let mut second = Session::default();
    let mut third = Session::default();
    second.open_snapshot(snapshot.clone());
    third.open_snapshot(snapshot.clone());
    assert_eq!(second.revision(), third.revision());
    let foreign = plan(&mut second);
    let own = plan(&mut third);
    assert!(third.apply(APPLY_UPDATE, &json!({"plan_token":foreign["plan_token"],"expected_revision":third.revision()})).is_err());
    assert_eq!(third.board_update_report().unwrap(), own);
    let cached = plan(&mut first);
    let footprint = first.project().unwrap().board.footprints()[0].id;
    edit(&mut first, SET_FOOTPRINT_TRANSFORM, json!({"footprint":format!("footprint-{footprint}"),"x_nm":1_000_000,"y_nm":2_000_000,"rotation":90}));
    assert!(first.board_update_report().is_none());
    assert!(first.apply(APPLY_UPDATE, &json!({"plan_token":cached["plan_token"],"expected_revision":first.revision()})).is_err());
    let cached = plan(&mut first);
    first.apply("edit.undo", &json!({})).unwrap();
    first.apply("edit.redo", &json!({})).unwrap();
    assert!(first.board_update_report().is_none());
    assert!(first.apply(APPLY_UPDATE, &json!({"plan_token":cached["plan_token"],"expected_revision":first.revision()})).is_err());
    let cached = plan(&mut first);
    first.open_snapshot(first.snapshot().unwrap());
    assert!(first.apply(APPLY_UPDATE, &json!({"plan_token":cached["plan_token"],"expected_revision":first.revision()})).is_err());
}

/// Successful no-op acceptance consumes authority but preserves bytes, accepted
/// capture identity, snapshot identity, revision and history.
#[test]
fn noop_apply_does_not_persist_preview_capture_or_create_history() {
    let mut session = initialized();
    let snapshot = session.snapshot().unwrap();
    let old_source = snapshot.board.baseline.as_ref().unwrap().source.clone();
    let report = plan(&mut session);
    let revision = session.revision();
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"]}));
    assert_eq!(session.revision(), revision);
    assert!(Arc::ptr_eq(&snapshot, &session.snapshot().unwrap()));
    assert_eq!(session.project().unwrap().board.baseline.as_ref().unwrap().source, old_source);
    assert!(session.board_update_report().is_none());
    assert!(session.apply(APPLY_UPDATE, &json!({"plan_token":report["plan_token"],"expected_revision":revision})).is_err());
}

/// Save-name adoption can replace an immutable input without changing numeric
/// revision, so that lifecycle path must also revoke a cached capability.
#[test]
fn saved_name_adoption_invalidates_preview_at_the_same_revision() {
    let mut session = initialized();
    let report = plan(&mut session);
    let snapshot = session.snapshot().unwrap();
    let revision = session.revision();
    let renamed = Arc::new(snapshot.renamed("Saved board").unwrap());
    assert!(session.adopt_saved_name(&snapshot, &renamed));
    assert_eq!(session.revision(), revision);
    assert!(session.cached_board_update().is_none());
    assert!(session.apply(APPLY_UPDATE, &json!({"plan_token":report["plan_token"],"expected_revision":revision})).is_err());
}

/// Pending placed choices persist independently of accepted geometry, then Apply
/// keeps placement ID/pose and adopts exactly the reviewed package/mapping.
#[test]
fn desired_package_roundtrip_then_atomic_apply_preserves_placement_pose() {
    let mut session = initialized();
    let ids: Vec<_> = session.project().unwrap().components.keys().copied().collect();
    let original = session.project().unwrap().board.footprints()[0].clone();
    let replacement = session.project().unwrap().board.assignments[&ids[1]].clone();
    edit(
        &mut session,
        ASSIGN_FOOTPRINT,
        json!({"component":format!("component-{}",ids[0]),"library":replacement.library,
        "definition":replacement.definition,"definition_revision":replacement.definition_revision,"mapping":{"1":"2","2":"1"}}),
    );
    assert_eq!(session.project().unwrap().board.footprints()[0].definition, original.definition);
    assert_eq!(session.inspect()["project"]["board"]["assignments"][0]["pending_update"], true);
    let pending = encode_documents(session.snapshot().unwrap()).unwrap();
    assert!(
        std::str::from_utf8(&pending[&crate::persistence::test_board_path(&pending)]).unwrap().contains(crate::persistence::CURRENT_BOARD_FORMAT)
    );
    let reopened = decode_documents(&pending).unwrap();
    assert_eq!(encode_documents(reopened.clone()).unwrap(), pending);
    assert_eq!(encode_documents(decode_packed(&encode_packed(reopened.clone()).unwrap()).unwrap().project).unwrap(), pending);
    let mut bad = pending.clone();
    let old_header = std::str::from_utf8(&bad[&crate::persistence::test_board_path(&bad)])
        .unwrap()
        .replace(crate::persistence::CURRENT_BOARD_FORMAT, "pcbcraft-board/10");
    bad.insert(crate::persistence::test_board_path(&bad), old_header.into_bytes());
    assert!(decode_documents(&bad).is_err());
    session.open_snapshot(reopened);
    assert!(session.board_update_report().is_none());
    let report = plan(&mut session);
    let detail = &report["component_details"][format!("component-{}", ids[0])];
    assert_eq!(detail["accepted"]["package"]["definition"], "resistor-0402");
    assert_eq!(detail["proposed"]["package"]["definition"], "resistor-0603");
    let before_apply = session.snapshot().unwrap();
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"]}));
    let changed = &session.project().unwrap().board.footprints()[0];
    assert_eq!((changed.id, changed.x_nm, changed.y_nm, changed.rotation), (original.id, original.x_nm, original.y_nm, original.rotation));
    assert_eq!(changed.definition, "resistor-0603");
    assert_eq!(changed.mapping.as_ref().unwrap()["1"], "2");
    assert_eq!(session.project().unwrap().board.baseline.as_ref().unwrap().source.capture_id.to_string(), report["source"]["capture_id"]);
    let applied = encode_documents(session.snapshot().unwrap()).unwrap();
    assert!(
        std::str::from_utf8(&applied[&crate::persistence::test_board_path(&applied)]).unwrap().contains(crate::persistence::CURRENT_BOARD_FORMAT)
    );
    session.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), encode_documents(before_apply).unwrap());
    session.apply("edit.redo", &json!({})).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), applied);
    assert_eq!(encode_documents(decode_documents(&applied).unwrap()).unwrap(), applied);
}

/// Selecting the accepted choice after a pending replacement actually resets
/// intent; an existing footprint match must not short-circuit that authored edit.
#[test]
fn resetting_desired_intent_restores_the_accepted_package_bytes() {
    let mut session = initialized();
    let ids: Vec<_> = session.project().unwrap().components.keys().copied().collect();
    let original = session.project().unwrap().board.assignments[&ids[0]].clone();
    let replacement = session.project().unwrap().board.assignments[&ids[1]].clone();
    let before = encode_documents(session.snapshot().unwrap()).unwrap();
    for choice in [replacement, original] {
        edit(
            &mut session,
            ASSIGN_FOOTPRINT,
            json!({"component":format!("component-{}",ids[0]),"library":choice.library,
            "definition":choice.definition,"definition_revision":choice.definition_revision,"mapping":choice.mapping}),
        );
    }
    assert!(!session.project().unwrap().board.has_pending_package_intent(session.project().unwrap()));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
}

/// First forwarding leaves new parts unplaced; later connectivity and removal
/// changes affect the accepted board only after their current preview is applied.
#[test]
fn fresh_forward_addition_connectivity_and_removal_share_one_apply_path() {
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    edit(&mut session, PLACE_RESISTOR, json!({"x_nm":0,"y_nm":0}));
    let id = *session.project().unwrap().components.keys().next().unwrap();
    let blocked = plan(&mut session);
    assert_eq!(blocked["can_apply"], false);
    let before = session.snapshot().unwrap();
    assert!(session.apply(APPLY_UPDATE, &json!({"plan_token":blocked["plan_token"],"expected_revision":session.revision()})).is_err());
    assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
    let definition = super::super::super::definition::basic_components("resistor-0402").unwrap();
    edit(
        &mut session,
        ASSIGN_FOOTPRINT,
        json!({"component":format!("component-{id}"),"library":definition.library,"definition":definition.id,"definition_revision":definition.revision,"mapping":{"1":"1","2":"2"}}),
    );
    let ready = plan(&mut session);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":ready["plan_token"]}));
    assert!(session.project().unwrap().board.footprints().is_empty());
    assert!(session.project().unwrap().board.baseline.is_some());
    edit(&mut session, PLACE_ASSIGNED_FOOTPRINT, json!({"component":format!("component-{id}"),"x_nm":0,"y_nm":0}));
    edit(&mut session, PLACE_RESISTOR, json!({"x_nm":10_000_000,"y_nm":0}));
    let new_id = *session.project().unwrap().components.keys().next_back().unwrap();
    edit(
        &mut session,
        ASSIGN_FOOTPRINT,
        json!({"component":format!("component-{new_id}"),"library":definition.library,"definition":definition.id,"definition_revision":definition.revision,"mapping":{"1":"1","2":"2"}}),
    );
    assert!(
        session
            .apply(
                PLACE_ASSIGNED_FOOTPRINT,
                &json!({"component":format!("component-{new_id}"),"x_nm":5_000_000,"y_nm":0,"expected_revision":session.revision()})
            )
            .is_err()
    );
    let symbols: Vec<_> = session.project().unwrap().symbols.iter().map(|symbol| symbol.id()).collect();
    edit(&mut session, CONNECT_PINS, json!({"from":{"symbol":symbols[0],"terminal":"1"},"to":{"symbol":symbols[1],"terminal":"2"}}));
    assert!(session.project().unwrap().board.baseline.as_ref().unwrap().nets.is_empty());
    let ready = plan(&mut session);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":ready["plan_token"]}));
    assert_eq!(session.project().unwrap().board.baseline.as_ref().unwrap().nets.len(), 1);
    assert!(!session.project().unwrap().board.by_component.contains_key(&new_id));
    edit(&mut session, DELETE_SYMBOL, json!({"symbol":symbols[0]}));
    assert_eq!(session.project().unwrap().board.footprints().len(), 1);
    let ready = plan(&mut session);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":ready["plan_token"]}));
    assert!(session.project().unwrap().board.footprints().is_empty());
    assert!(!session.project().unwrap().board.baseline.as_ref().unwrap().components.contains_key(&id));
}

/// Revalidation catches an invalid cached candidate without any partial physical
/// mutation. Runtime cache entries are never client-supplied project documents.
#[test]
fn failed_candidate_validation_is_atomic_and_uninitialized_legacy_is_explicit() {
    let mut legacy = super::super::tests::fixture();
    let before = legacy.snapshot().unwrap();
    assert!(legacy.execute(PREVIEW_UPDATE, &json!({"expected_revision":legacy.revision()})).is_err());
    assert!(Arc::ptr_eq(&before, &legacy.snapshot().unwrap()));
    let mut session = initialized();
    let symbol = session.project().unwrap().symbols[0].id();
    edit(&mut session, DELETE_SYMBOL, json!({"symbol":symbol}));
    let report = plan(&mut session);
    let snapshot = session.snapshot().unwrap();
    let revision = session.revision();
    let Some(ReviewSlot::Eco(plan)) = session.update_plan.as_mut() else { panic!("missing native ECO preview") };
    assert!(matches!(plan.payload, Payload::LegacyLazy));
    plan.proposed.components.values_mut().next().unwrap().package.as_mut().unwrap().mapping.insert("1".into(), "INVALID".into());
    assert!(session.checked_eco_candidate().is_none());
    let Some(ReviewSlot::Eco(plan)) = &session.update_plan else { panic!("missing captured inputs") };
    let native = apply_candidate(&snapshot, &plan.accepted, &plan.proposed).unwrap_err();
    let before = encode_documents(snapshot.clone()).unwrap();
    let history = (session.undo.len(), session.redo.len());
    use crate::board::relations::{
        probes::{Op, trace},
        tests::Observe,
    };
    let observer: Arc<Observe> = Arc::default();
    session.observe_edits(Some(observer.clone()));
    let (result, ops) = trace(|| session.apply(APPLY_UPDATE, &json!({"plan_token":report["plan_token"],"expected_revision":revision})));
    assert_eq!(ops, [Op::BuildEco]);
    assert_eq!(result.unwrap_err().to_string(), native);
    assert_eq!(session.revision(), revision);
    assert_eq!((session.undo.len(), session.redo.len()), history);
    assert!(Arc::ptr_eq(&snapshot, &session.snapshot().unwrap()));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
    assert!(observer.0.lock().unwrap().is_empty());
    assert!(session.checked_eco_candidate().is_none());
}

/// Counting serialization stops before oversized complete reports can be cached.
#[test]
fn complete_report_limit_is_enforced_without_retaining_payload() {
    let mut writer = ReportSize { bytes: MAX_PREVIEW_BYTES - 1 };
    writer.write_all(b"x").unwrap();
    assert!(writer.write_all(b"x").is_err());
    assert_eq!(writer.bytes, MAX_PREVIEW_BYTES);
}

mod annotation;
mod eligibility;
mod relink;

/// Build an accepted board of the requested size using only project, schematic and PCB commands.
fn removal_fixture(accepted_parts: u64, connected: bool) -> Session {
    let mut session = super::super::tests::fixture();
    stage_parts(&mut session, accepted_parts - 2, true);
    if connected {
        let symbols = &session.project().unwrap().symbols;
        let (first, second) = (symbols[0].id(), symbols[1].id());
        edit(&mut session, CONNECT_PINS, json!({"from":{"symbol":first,"terminal":"1"},"to":{"symbol":second,"terminal":"1"}}));
    }
    edit(&mut session, INITIALIZE_UPDATE_BASELINE, json!({}));
    session
}

/// Delete schematic symbols, leaving their accepted board predecessors pending review.
fn stage_removals(session: &mut Session, count: usize) {
    let symbols: Vec<_> = session.project().unwrap().symbols.iter().take(count).map(|symbol| symbol.id()).collect();
    assert_eq!(symbols.len(), count);
    for symbol in symbols {
        edit(session, DELETE_SYMBOL, json!({"symbol":symbol}));
    }
}

/// Removing 30% is refused through both Apply modes without confirmation, with no
/// authored mutation. The same plan can be explicitly confirmed and undone in one step.
#[test]
fn removal_safety_refuses_thirty_percent_without_confirmation() {
    let mut session = removal_fixture(40, false);
    stage_removals(&mut session, 12);
    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    session.open_snapshot(decode_documents(&saved).unwrap());
    let report = plan(&mut session);
    let parts = report["removal_safety"]["parts"].as_array().unwrap();
    assert_eq!(report["removal_safety"]["limit"], 10);
    let accepted = session.project().unwrap().board.baseline.as_ref().unwrap();
    let removed: Vec<_> = accepted
        .components
        .iter()
        .filter(|(id, _)| !session.project().unwrap().components.contains_key(id))
        .map(|(id, part)| (format!("component-{id}"), part.reference.clone()))
        .collect();
    assert_eq!(removed.len(), 12);
    assert_eq!(parts.len(), removed.len());
    for (part, (id, reference)) in parts.iter().zip(removed) {
        assert_eq!(part["part_id"], id);
        assert_eq!(part["reference"], reference);
    }
    let token = &report["plan_token"];
    let revision = session.revision();
    let before = session.snapshot().unwrap();
    for mut params in [json!({}), json!({"exclude_changes":[]}), json!({"confirm_removals":false})] {
        params["plan_token"] = token.clone();
        params["expected_revision"] = json!(revision);
        let error = session.apply(APPLY_UPDATE, &params).unwrap_err();
        assert!(error.to_string().contains("remove 12 of 40 accepted parts (limit 10)"), "{error}");
        assert_eq!(session.revision(), revision);
        assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
        assert_eq!(session.board_update_report().unwrap(), report);
    }
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":token,"confirm_removals":true}));
    assert_eq!(session.revision(), revision + 1);
    let accepted = session.snapshot().unwrap();
    assert_eq!(accepted.board.baseline.as_ref().unwrap().components.len(), 28);
    assert!(accepted.board.footprints().is_empty());
    assert!(session.cached_board_update().is_none());
    let updated = encode_documents(accepted).unwrap();
    assert_eq!(encode_documents(decode_documents(&updated).unwrap()).unwrap(), updated);
    session.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), saved);
}

/// Both parameter validation and execution accept integer-valued JSON floats, not truncation or saturation.
#[test]
fn removal_limit_accepts_only_whole_numbers_in_range() {
    let mut session = initialized();
    for limit in [0, 11, u32::MAX, 10] {
        edit(&mut session, crate::SET_REMOVAL_LIMIT, json!({"limit":f64::from(limit)}));
        assert_eq!(plan(&mut session)["removal_safety"]["limit"], limit);
    }
    assert_eq!(session.project().unwrap().board.removal_limit, None);
    let revision = session.revision();
    for limit in [json!(-1.0), json!(11.5), json!(4294967296.0), json!(4294967296_u64), json!("11"), Value::Null] {
        let result = session.apply(crate::SET_REMOVAL_LIMIT, &json!({"limit":limit,"expected_revision":revision}));
        assert!(matches!(result, Err(CommandError::InvalidParams(_))), "limit: {limit}");
        assert_eq!(session.revision(), revision);
    }
}

/// The fixed limit survives reopening, while undo and reset recover the original bytes.
#[test]
fn removal_limit_round_trip_and_inclusive_boundary() {
    let mut session = removal_fixture(44, false);
    stage_removals(&mut session, 11);
    let original = encode_documents(session.snapshot().unwrap()).unwrap();
    assert_eq!(plan(&mut session)["removal_safety"]["limit"], 10);
    edit(&mut session, crate::SET_REMOVAL_LIMIT, json!({"limit":11}));
    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    assert_ne!(original, saved);
    session.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), original);
    session.open_snapshot(decode_documents(&saved).unwrap());
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), saved);
    let report = plan(&mut session);
    assert_eq!(report["removal_safety"]["limit"], 11);
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"]}));
    session.apply("edit.undo", &json!({})).unwrap();
    edit(&mut session, crate::SET_REMOVAL_LIMIT, json!({"limit":10}));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), original);
}

/// Preview and Apply exclusions compose, and the reported list is precisely the reviewed subset.
#[test]
fn removal_safety_applies_only_the_retained_parts() {
    let mut session = removal_fixture(6, false);
    stage_removals(&mut session, 4);
    edit(&mut session, crate::SET_REMOVAL_LIMIT, json!({"limit":2}));
    let full = plan(&mut session);
    let parts = full["removal_safety"]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 4);
    edit(&mut session, PREVIEW_UPDATE, json!({"exclude_changes":[parts[0]["choice"]]}));
    let report = session.board_update_report().unwrap();
    assert_eq!(report["removal_safety"]["parts"], json!(&parts[1..]));
    let token = &report["plan_token"];
    let error = session.apply(APPLY_UPDATE, &json!({"plan_token":token,"expected_revision":session.revision()})).unwrap_err();
    assert!(error.to_string().contains("remove 3 of 6"), "{error}");
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":token,"exclude_changes":[parts[1]["choice"]]}));
    let residual = plan(&mut session);
    let pending = residual["removal_safety"]["parts"].as_array().unwrap();
    assert_eq!(pending.len(), 2);
    for (remaining, deferred) in pending.iter().zip(parts) {
        assert_eq!(remaining["part_id"], deferred["part_id"]);
    }
}

/// Count parts, not checkboxes. Deferring a shared choice omits both connected removals.
#[test]
fn removal_safety_counts_each_part_in_a_selected_group() {
    let mut session = removal_fixture(20, true);
    stage_removals(&mut session, 11);
    let report = plan(&mut session);
    let choices = &report["change_choices"];
    let group = &choices[0]["id"];
    assert_eq!(*group, choices[1]["id"]);
    let revision = session.revision();
    let error =
        session.apply(APPLY_UPDATE, &json!({"plan_token":report["plan_token"],"exclude_changes":[],"expected_revision":revision})).unwrap_err();
    assert!(error.to_string().contains("remove 11 of 20 accepted parts (limit 10)"), "{error}");
    edit(&mut session, APPLY_UPDATE, json!({"plan_token":report["plan_token"],"exclude_changes":[group]}));
    let residual = plan(&mut session);
    assert_eq!(residual["removal_safety"]["parts"].as_array().unwrap().len(), 2);
    assert_eq!(session.project().unwrap().board.footprints().len(), 2);
}

/// Editing the removal limit changes no copper, so boards with arcs or teardrops accept it,
/// preserve that geometry across save/reopen, and undo cleanly back to the original bytes.
#[test]
fn removal_limit_can_be_edited_on_boards_with_arcs_and_teardrops() {
    use crate::board::{arc, setup, teardrop};
    use crate::{ADD_DRAWING, ADD_TRACKS, ADD_VIA, schematic::Point};

    for arc in [true, false] {
        let mut s = initialized();
        edit(&mut s, crate::INITIALIZE_BOARD_SETUP, json!({"copper_layers":2,"resolve_existing_footprints":true}));
        let board = s.project().unwrap().board_target().unwrap().board;
        let layer = s.project().unwrap().board_setup().unwrap().copper_stack().next().unwrap().layer;
        if arc {
            let track = arc::ArcTrack {
                id: Uuid::from_u128(0xa11c),
                layer,
                width_nm: 250_000,
                center: Point { x_nm: 0, y_nm: 0 },
                start: Point { x_nm: 5_000_000, y_nm: 0 },
                end: Point { x_nm: 0, y_nm: 5_000_000 },
                direction: arc::Direction::Clockwise,
            };
            edit(&mut s, arc::SET_ARCS, json!({"board":board,"arcs":[track]}));
            assert_eq!(s.project().unwrap().board.arcs.len(), 1);
        } else {
            let outline = s.project().unwrap().board_setup().unwrap().layers().iter().find(|l| l.purpose == setup::LayerPurpose::Outline).unwrap().id;
            let raw = [(-5_000_000, -5_000_000), (5_000_000, -5_000_000), (5_000_000, 5_000_000), (-5_000_000, 5_000_000)];
            let corners = raw.map(|(x_nm, y_nm)| Point { x_nm, y_nm });
            edit(&mut s, ADD_DRAWING, json!({"board":board,"layer":outline,"points":corners,"closed":true,"stroke_nm":10_000}));
            let via_at = Point { x_nm: 0, y_nm: 0 };
            let end = Point { x_nm: 600_000, y_nm: 0 };
            edit(&mut s, ADD_VIA, json!({"board":board,"at":via_at,"via_diameter_nm":500_000,"via_drill_nm":300_000}));
            edit(&mut s, ADD_TRACKS, json!({"board":board,"layer":layer,"width_nm":100_000,"points":[via_at,end]}));
            let physical = s.project().unwrap().boards().next().unwrap();
            let record = teardrop::Record {
                id: Uuid::from_u128(0xd20f),
                via: physical.vias()[0].id,
                track: physical.tracks()[0].id,
                parameters: teardrop::Parameters { length: teardrop::Length::Percent(20), max_length_nm: None, width_pct: 80, max_width_nm: None },
            };
            edit(&mut s, teardrop::EDIT_TEARDROPS, json!({"board":board,"edits":{"add":[record],"remove":[]}}));
            assert_eq!(s.project().unwrap().board.teardrops, vec![record]);
        }

        let before = encode_documents(s.snapshot().unwrap()).unwrap();
        edit(&mut s, crate::SET_REMOVAL_LIMIT, json!({"board":board,"limit":4}));
        assert_eq!(s.project().unwrap().board.removal_limit, Some(4), "arc {arc}");
        if arc {
            assert_eq!(s.project().unwrap().board.arcs.len(), 1);
        } else {
            assert_eq!(s.project().unwrap().board.teardrops.len(), 1);
        }
        let saved = encode_documents(s.snapshot().unwrap()).unwrap();
        let reopened = decode_documents(&saved).unwrap();
        assert_eq!(reopened.board.removal_limit, Some(4), "arc {arc}");
        if arc {
            assert_eq!(reopened.board.arcs.len(), 1);
        } else {
            assert_eq!(reopened.board.teardrops.len(), 1);
        }
        assert_eq!(encode_documents(reopened).unwrap(), saved, "arc {arc}");

        s.apply("edit.undo", &json!({})).unwrap();
        assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before, "arc {arc}");
    }
}
