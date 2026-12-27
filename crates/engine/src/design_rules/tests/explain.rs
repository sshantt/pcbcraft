use super::*;
use crate::{
    board::{
        setup::LayerPurpose,
        track::tests::{copper_layers, view},
    },
    nets::ClassTarget,
    schematic::Point,
};

fn explain(session: &mut Session, params: Value) -> Value {
    session.execute(EXPLAIN, &params).unwrap()
}

fn kind_row<'a>(reply: &'a Value, kind: &str) -> &'a Value {
    reply["kinds"].as_array().unwrap().iter().find(|row| row["kind"] == kind).unwrap_or_else(|| panic!("missing kind {kind} in {reply:#}"))
}

fn create_set(session: &mut Session, name: &str, values: Value) -> Uuid {
    let before: Vec<_> = session.project().unwrap().rule_sets().iter().map(|s| s.id).collect();
    edit(session, CREATE, json!({"definition":{"name":name,"values":values}})).unwrap();
    session.project().unwrap().rule_sets().iter().find(|s| !before.contains(&s.id)).unwrap().id
}

fn assign_pad_to_classes(session: &mut Session, pad_address: &str, classes: &[Uuid]) -> Uuid {
    let target = view(session).net_class_target_for_copper(pad_address).unwrap().unwrap();
    edit(session, crate::nets::SET_CLASSES, json!({"target": target, "classes": classes})).unwrap();
    let updated = view(session).net_class_target_for_copper(pad_address).unwrap().unwrap();
    session.project().unwrap().class_target(&updated).unwrap().0.expect("expected persistent net after class assignment")
}

/// `rules.explain` shares the exact resolution core with `rules.inspect`: every kind's effective
/// value, policy, level, warnings and conflicts match, constraints combine without fabricating a
/// single winner, sources name inline vs rule sets, and outranked/disabled/non-matching reasons
/// are explicit without altering project revision, snapshot or undo history.
#[test]
fn explain_shares_resolution_shows_sources_combining_outranked_disabled_and_conflicts() {
    let mut s = routed_fixture();
    let board = board_id(&s);
    let layers = copper_layers(&s);
    let top = layers[0];
    let bottom = layers[1];
    let pad_address = {
        let v = view(&s);
        let fp = v.footprints().find(|fp| !fp.component.is_empty()).unwrap();
        let pad = fp.pads.iter().find(|p| p.net.is_some()).unwrap();
        format!("{}:{}", fp.id, pad.number)
    };
    let power = class(&mut s, "Power");
    let hv = class(&mut s, "HighVoltage");
    let net = assign_pad_to_classes(&mut s, &pad_address, &[power, hv]);

    // Named rule set for shared source provenance.
    let set_id = create_set(&mut s, "HV Baseline", json!({"clearance_nm": 350_000, "max_via_diameter_nm": 700_000}));

    // 1. Combining hard minimums at class level: 350k (from set) + 350k (inline tie) + 250k (less restrictive),
    //    plus outranked by level (board), outranked by priority (class priority 0 vs 5), disabled in live mode,
    //    and non-matching (bottom layer + class_pair).
    let set_rule = create(
        &mut s,
        json!({
            "name":"HV Set Clearance","kind":"clearance_nm","scope":{"net_classes":[hv]},"rule_set":set_id,
            "priority":5,"enabled":{"live":true,"full":true}
        }),
    );
    let tied_inline = create(
        &mut s,
        json!({
            "name":"Power Matched Clearance","kind":"clearance_nm","scope":{"net_classes":[power]},"value_nm":350_000,
            "priority":5,"enabled":{"live":true,"full":true}
        }),
    );
    let weaker_class = create(
        &mut s,
        json!({
            "name":"Power Weaker Clearance","kind":"clearance_nm","scope":{"net_classes":[power]},"value_nm":250_000,
            "priority":5,"enabled":{"live":true,"full":true}
        }),
    );
    let lower_priority = create(
        &mut s,
        json!({
            "name":"Class Low Priority","kind":"clearance_nm","scope":{"net_classes":[power]},"value_nm":500_000,
            "priority":1,"enabled":{"live":true,"full":true}
        }),
    );
    let board_rule = create(&mut s, definition("Board Clearance", "clearance_nm", json!({"boards":[board]}), 150_000));
    let full_only = create(
        &mut s,
        json!({
            "name":"Net Full Only","kind":"clearance_nm","scope":{"nets":[net]},"value_nm":450_000,
            "priority":0,"enabled":{"live":false,"full":true}
        }),
    );
    let bottom_only = create(
        &mut s,
        definition("Bottom Clearance", "clearance_nm", json!({"net_classes":[power],"layer":bottom}), 900_000),
    );
    let pair_rule = create(&mut s, definition("Pair Clearance", "clearance_nm", json!({"class_pair":[power, hv]}), 800_000));

    // 2. Layer-axis outranking on min_track_width_nm (all < outer group < top layer).
    let width_all = create(&mut s, definition("Width All", "min_track_width_nm", json!({"net_classes":[power]}), 200_000));
    let width_group = create(
        &mut s,
        definition("Width Outer", "min_track_width_nm", json!({"net_classes":[power],"layer_group":"outer"}), 250_000),
    );
    let width_layer = create(
        &mut s,
        definition("Width Top", "min_track_width_nm", json!({"net_classes":[power],"layer":top}), 300_000),
    );

    // 3. Equal-rank preference disagreement on preferred_track_width_nm -> explicit conflict, no effective value.
    let pref_a = create(&mut s, definition("Pref A", "preferred_track_width_nm", json!({"net_classes":[power]}), 350_000));
    let pref_b = create(&mut s, definition("Pref B", "preferred_track_width_nm", json!({"net_classes":[hv]}), 400_000));

    // 4. Cross-property hard-limit conflict on via diameters (min 800k > max 700k from set).
    let _via_min = create(&mut s, definition("Min Via", "min_via_diameter_nm", json!({"net_classes":[power]}), 800_000));
    let _via_max = create(
        &mut s,
        json!({
            "name":"Max Via Set","kind":"max_via_diameter_nm","scope":{"net_classes":[hv]},"rule_set":set_id,
            "priority":0,"enabled":{"live":true,"full":true}
        }),
    );

    let before_snap = s.snapshot().unwrap();
    let before_rev = s.revision();
    let before_undo = s.undo.len();
    let before_redo = s.redo.len();

    let live = explain(
        &mut s,
        json!({"board":board,"net":net,"layer":top,"mode":"live","include_non_matching":true}),
    );

    // Read-only guarantee: project snapshot, revision and undo/redo history untouched.
    assert!(Arc::ptr_eq(&before_snap, &s.snapshot().unwrap()));
    assert_eq!((s.revision(), s.undo.len(), s.redo.len()), (before_rev, before_undo, before_redo));
    assert_eq!(live["revision"], before_rev);
    assert_eq!(live["class_pair_rules_excluded"], 1);
    assert_eq!(live["kinds"].as_array().unwrap().len(), RULE_KINDS.len());

    // Parity against `rules.inspect(resolve=...)` for every single one of the 11 RULE_KINDS.
    for kind in RULE_KINDS {
        let inspected = s
            .execute(INSPECT, &json!({"resolve":{"board":board,"net":net,"layer":top,"kind":kind.as_str(),"mode":"live"}}))
            .unwrap();
        let explained = kind_row(&live, kind.as_str());
        assert_eq!(explained["level"], inspected["level"], "level parity for {}", kind.as_str());
        assert_eq!(explained["conflicts"], inspected["conflicts"], "conflicts parity for {}", kind.as_str());
        let expected_warnings = inspected.get("warnings").cloned().unwrap_or_else(|| json!([]));
        let actual_warnings = explained.get("warnings").cloned().unwrap_or_else(|| json!([]));
        assert_eq!(actual_warnings, expected_warnings, "warnings parity for {}", kind.as_str());
        let inspected_eff = inspected["winner"].as_object().and_then(|w| w.get("value_nm")).cloned().unwrap_or(Value::Null);
        assert_eq!(explained["effective_value_nm"], inspected_eff, "effective_value_nm parity for {}", kind.as_str());
    }

    // Check clearance_nm combining: NO fabricated single winner — BOTH 350k rules are in active_rules!
    let clearance = kind_row(&live, "clearance_nm");
    assert_eq!(clearance["status"], "resolved");
    assert_eq!(clearance["policy"], "stricter_minimum");
    assert_eq!(clearance["level"], "class");
    assert_eq!(clearance["effective_value_nm"], 350_000);
    assert_eq!(clearance["combining"], true);
    let active_ids: Vec<&str> = clearance["active_rules"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    let mut expected_active = [set_rule.to_string(), tied_inline.to_string()];
    expected_active.sort();
    assert_eq!(active_ids, expected_active.iter().map(String::as_str).collect::<Vec<_>>());
    // Rule-set provenance vs inline provenance.
    let set_active = clearance["active_rules"].as_array().unwrap().iter().find(|r| r["id"] == set_rule.to_string()).unwrap();
    assert_eq!(set_active["source"], json!({"kind":"rule_set","id":set_id,"revision":1,"name":"HV Baseline"}));
    let inline_active = clearance["active_rules"].as_array().unwrap().iter().find(|r| r["id"] == tied_inline.to_string()).unwrap();
    assert_eq!(inline_active["source"], json!({"kind":"inline"}));

    // Check every entry's status, outcome, outranked_by axis and mismatches.
    let entry = |id: Uuid| {
        clearance["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == id.to_string())
            .unwrap_or_else(|| panic!("missing entry {id} in {clearance:#}"))
    };
    assert_eq!((&entry(set_rule)["outcome"], &entry(set_rule)["status"]), (&json!("applied"), &json!("active")));
    assert_eq!((&entry(tied_inline)["outcome"], &entry(tied_inline)["status"]), (&json!("applied"), &json!("active")));
    assert_eq!((&entry(weaker_class)["outcome"], &entry(weaker_class)["status"]), (&json!("rejected"), &json!("less_restrictive")));
    assert_eq!(
        (&entry(lower_priority)["outcome"], &entry(lower_priority)["status"], &entry(lower_priority)["outranked_by"]),
        (&json!("rejected"), &json!("outranked"), &json!("priority"))
    );
    assert_eq!(
        (&entry(board_rule)["outcome"], &entry(board_rule)["status"], &entry(board_rule)["outranked_by"]),
        (&json!("rejected"), &json!("outranked"), &json!("level"))
    );
    assert_eq!((&entry(full_only)["outcome"], &entry(full_only)["status"]), (&json!("rejected"), &json!("disabled")));
    assert_eq!(
        (&entry(bottom_only)["status"], &entry(bottom_only)["mismatches"]),
        (&json!("not_matching"), &json!(["layer"]))
    );
    assert_eq!(
        (&entry(pair_rule)["status"], &entry(pair_rule)["mismatches"]),
        (&json!("not_matching"), &json!(["class_pair"]))
    );
    // Invariant: outranked_by is NEVER "id".
    for e in clearance["entries"].as_array().unwrap() {
        assert_ne!(e.get("outranked_by").and_then(Value::as_str), Some("id"));
    }

    // Without include_non_matching, bottom_only and pair_rule are excluded while disabled full_only remains visible.
    let live_default = explain(&mut s, json!({"board":board,"net":net,"layer":top,"mode":"live","kind":"clearance_nm"}));
    assert_eq!(live_default["kinds"].as_array().unwrap().len(), 1);
    let default_ids: Vec<&str> =
        kind_row(&live_default, "clearance_nm")["entries"].as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap()).collect();
    assert!(default_ids.contains(&full_only.to_string().as_str()));
    assert!(!default_ids.contains(&bottom_only.to_string().as_str()));
    assert!(!default_ids.contains(&pair_rule.to_string().as_str()));

    // Switching to full mode activates the net-level full-only rule (450k), outranking all class rules by level!
    let full = explain(&mut s, json!({"board":board,"net":net,"layer":top,"mode":"full","kind":"clearance_nm"}));
    let full_clearance = kind_row(&full, "clearance_nm");
    assert_eq!(full_clearance["effective_value_nm"], 450_000);
    assert_eq!(full_clearance["level"], "net");
    assert_eq!(full_clearance["combining"], false);
    let full_set_entry =
        full_clearance["entries"].as_array().unwrap().iter().find(|e| e["id"] == set_rule.to_string()).unwrap();
    assert_eq!((&full_set_entry["status"], &full_set_entry["outranked_by"]), (&json!("outranked"), &json!("level")));

    // Check layer-axis outranking on min_track_width_nm.
    let width = kind_row(&live, "min_track_width_nm");
    assert_eq!(width["effective_value_nm"], 300_000);
    let w_entry = |id: Uuid| width["entries"].as_array().unwrap().iter().find(|e| e["id"] == id.to_string()).unwrap();
    assert_eq!(w_entry(width_layer)["status"], "active");
    assert_eq!((&w_entry(width_group)["status"], &w_entry(width_group)["outranked_by"]), (&json!("outranked"), &json!("layer")));
    assert_eq!((&w_entry(width_all)["status"], &w_entry(width_all)["outranked_by"]), (&json!("outranked"), &json!("layer")));

    // Check equal-rank preference conflict on preferred_track_width_nm.
    let pref = kind_row(&live, "preferred_track_width_nm");
    assert_eq!(pref["status"], "conflict");
    assert_eq!(pref["effective_value_nm"], Value::Null);
    assert_eq!(pref["combining"], true);
    assert_eq!(pref["active_rules"], json!([]));
    assert_eq!(pref["conflicts"].as_array().unwrap().len(), 1);
    for id in [pref_a, pref_b] {
        let e = pref["entries"].as_array().unwrap().iter().find(|e| e["id"] == id.to_string()).unwrap();
        assert_eq!((&e["outcome"], &e["status"]), (&json!("rejected"), &json!("conflicting")));
    }

    // Check cross-property hard-limit conflict on min/max via diameter.
    for kind in ["min_via_diameter_nm", "max_via_diameter_nm"] {
        let row = kind_row(&live, kind);
        assert_eq!(row["status"], "conflict", "{row:#}");
        assert_eq!(row["effective_value_nm"], Value::Null, "{row:#}");
        assert!(!row["conflicts"].as_array().unwrap().is_empty(), "{row:#}");
        assert_eq!(row["entries"][0]["status"], "conflicting", "{row:#}");
    }
}

/// Addressing every supported copper object (`track`, `arc`, `via`, `pad`, `zone`) by `object`
/// infers object kind, layer, location, part instance and net membership accurately and refuses
/// invalid layer combinations or mixed selectors.
#[test]
fn explain_addresses_track_arc_via_pad_and_zone_and_validates_errors() {
    let mut s = routed_fixture();
    let board = board_id(&s);
    let layers = copper_layers(&s);
    let top = layers[0];
    let bottom = layers[1];

    // Pick a placed pad tied to a schematic component and assign its net to a class + component to a part group.
    let (pad_address, pad_center, component_id) = {
        let v = view(&s);
        let fp = v.footprints().find(|fp| !fp.component.is_empty()).unwrap();
        let pad = fp.pads.iter().find(|p| p.net.is_some() && p.copper.is_some()).unwrap();
        (format!("{}:{}", fp.id, pad.number), pad.center, fp.component.clone())
    };
    let cls = class(&mut s, "SigClass");
    let net = assign_pad_to_classes(&mut s, &pad_address, &[cls]);
    edit(&mut s, crate::part_groups::CREATE, json!({"name":"Analog"})).unwrap();
    let pg = s.project().unwrap().part_groups().groups[0].id;
    edit(&mut s, crate::part_groups::SET_GROUPS, json!({"part_instance":component_id,"groups":[pg]})).unwrap();

    // Add a track on top touching pad_center, an arc on bottom, a via at pad_center+2mm, and a zone on bottom.
    let p2 = Point { x_nm: pad_center.x_nm + 2_000_000, y_nm: pad_center.y_nm };
    edit(&mut s, crate::ADD_TRACKS, json!({"board":board,"layer":top,"width_nm":250_000,"points":[pad_center, p2]})).unwrap();
    let track_id = view(&s).tracks().last().unwrap().id;

    let arc_id = Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_00a1);
    let arc_center = Point { x_nm: 30_000_000, y_nm: 30_000_000 };
    let arc_start = Point { x_nm: 32_000_000, y_nm: 30_000_000 };
    let arc_end = Point { x_nm: 30_000_000, y_nm: 32_000_000 };
    edit(
        &mut s,
        crate::board::arc::SET_ARCS,
        json!({"board":board,"arcs":[{"id":arc_id,"layer":bottom,"width_nm":250_000,"center":arc_center,"start":arc_start,"end":arc_end,"direction":"counterclockwise"}]}),
    )
    .unwrap();

    let via_at = Point { x_nm: pad_center.x_nm + 4_000_000, y_nm: pad_center.y_nm };
    let net_target = ClassTarget::Persistent { project: s.project().unwrap().id(), scope: s.project().unwrap().net_scope(), net };
    edit(&mut s, crate::ADD_VIA, json!({"board":board,"at":via_at,"target":net_target})).unwrap();
    let via_id = view(&s).vias().last().unwrap().id;

    let zone_pts = [
        Point { x_nm: -5_000_000, y_nm: -5_000_000 },
        Point { x_nm: 5_000_000, y_nm: -5_000_000 },
        Point { x_nm: 5_000_000, y_nm: 5_000_000 },
        Point { x_nm: -5_000_000, y_nm: 5_000_000 },
    ];
    edit(
        &mut s,
        crate::board::zones::ADD_ZONE,
        json!({"board":board,"layer":bottom,"target":net_target,"points":zone_pts}),
    )
    .unwrap();
    let zone_id = view(&s).zones().last().unwrap().id;

    // Scoped rules tailored to each inferred selector.
    create(&mut s, definition("Track Top", "clearance_nm", json!({"net_classes":[cls],"layer":top,"object_kinds":["track"]}), 260_000));
    create(&mut s, definition("Arc Bottom", "clearance_nm", json!({"boards":[board],"layer":bottom,"object_kinds":["arc"]}), 270_000));
    create(
        &mut s,
        definition(
            "Via Region",
            "clearance_nm",
            json!({
                "boards":[board],
                "object_kinds":["via"],
                "regions":[{"min":{"x_nm":via_at.x_nm - 1_000_000,"y_nm":via_at.y_nm - 1_000_000},"max":{"x_nm":via_at.x_nm + 1_000_000,"y_nm":via_at.y_nm + 1_000_000}}]
            }),
            280_000,
        ),
    );
    create(&mut s, definition("Analog Pad", "clearance_nm", json!({"part_groups":[pg],"object_kinds":["pad"]}), 290_000));
    create(&mut s, definition("Bottom Zone", "clearance_nm", json!({"net_classes":[cls],"layer":bottom,"object_kinds":["zone"]}), 310_000));

    // Track: infers top layer, track kind, persistent net & class.
    let track_ex = explain(&mut s, json!({"board":board,"object":track_id,"mode":"live","kind":"clearance_nm"}));
    assert_eq!(track_ex["target"]["object_kind"], "track");
    assert_eq!(track_ex["target"]["layer"], top.to_string());
    assert_eq!(track_ex["target"]["net"], net.to_string());
    assert_eq!(track_ex["target"]["net_state"], "persistent");
    assert_eq!(kind_row(&track_ex, "clearance_nm")["effective_value_nm"], 260_000);

    // Arc: infers bottom layer, arc kind, unassigned net.
    let arc_ex = explain(&mut s, json!({"board":board,"object":arc_id,"mode":"live","kind":"clearance_nm"}));
    assert_eq!(arc_ex["target"]["object_kind"], "arc");
    assert_eq!(arc_ex["target"]["layer"], bottom.to_string());
    assert_eq!(arc_ex["target"]["net_state"], "unassigned");
    assert_eq!(kind_row(&arc_ex, "clearance_nm")["effective_value_nm"], 270_000);

    // Via: infers via kind, via.at point (matches region!), persistent net.
    let via_ex = explain(&mut s, json!({"board":board,"object":via_id,"mode":"live","kind":"clearance_nm"}));
    assert_eq!(via_ex["target"]["object_kind"], "via");
    assert_eq!(via_ex["target"]["at"], json!(via_at));
    assert_eq!(kind_row(&via_ex, "clearance_nm")["effective_value_nm"], 280_000);

    // Pad: infers pad kind, pad.center, part_instance & part_groups (matches Analog Pad rule!).
    let pad_ex = explain(&mut s, json!({"board":board,"object":pad_address,"mode":"live","kind":"clearance_nm"}));
    assert_eq!(pad_ex["target"]["object_kind"], "pad");
    assert_eq!(pad_ex["target"]["part_instance"], component_id);
    assert_eq!(pad_ex["target"]["part_groups"], json!([pg]));
    assert_eq!(kind_row(&pad_ex, "clearance_nm")["effective_value_nm"], 290_000);

    // Zone: infers zone kind, single layer (bottom), persistent net & class.
    let zone_ex = explain(&mut s, json!({"board":board,"object":zone_id,"mode":"live","kind":"clearance_nm"}));
    assert_eq!(zone_ex["target"]["object_kind"], "zone");
    assert_eq!(zone_ex["target"]["layer"], bottom.to_string());
    assert_eq!(zone_ex["target"]["net"], net.to_string());
    assert_eq!(kind_row(&zone_ex, "clearance_nm")["effective_value_nm"], 310_000);

    // Error checks: mutual exclusion, mismatched layer on track/arc/zone, non-copper layer on via, unknown object.
    assert!(matches!(
        s.execute(EXPLAIN, &json!({"board":board,"object":track_id,"net":net,"mode":"live"})),
        Err(CommandError::InvalidParams(_))
    ));
    assert!(matches!(
        s.execute(EXPLAIN, &json!({"board":board,"object":track_id,"layer":bottom,"mode":"live"})),
        Err(CommandError::InvalidParams(_))
    ));
    assert!(matches!(
        s.execute(EXPLAIN, &json!({"board":board,"object":arc_id,"layer":top,"mode":"live"})),
        Err(CommandError::InvalidParams(_))
    ));
    assert!(matches!(
        s.execute(EXPLAIN, &json!({"board":board,"object":zone_id,"layer":top,"mode":"live"})),
        Err(CommandError::InvalidParams(_))
    ));
    let non_copper = view(&s).setup().unwrap().layers().iter().find(|l| l.purpose != LayerPurpose::Copper).unwrap().id;
    assert!(matches!(
        s.execute(EXPLAIN, &json!({"board":board,"object":via_id,"layer":non_copper,"mode":"live"})),
        Err(CommandError::InvalidParams(_))
    ));
    assert!(matches!(
        s.execute(EXPLAIN, &json!({"board":board,"object":Uuid::from_u128(0xdead_beef),"mode":"live"})),
        Err(CommandError::NotFound(_))
    ));
    assert!(matches!(
        s.execute(EXPLAIN, &json!({"board":board,"object":"footprint-999:1","mode":"live"})),
        Err(CommandError::NotFound(_))
    ));
}

/// Hard-limit vs preference cross-property conflict invalidates the preference while preserving
/// the hard limit's effective value, matching `rules.inspect`.
#[test]
fn explain_preserves_hard_limit_when_preference_conflicts() {
    let mut s = board_fixture();
    let board = board_id(&s);
    create(&mut s, definition("Min Width", "min_track_width_nm", json!({"boards":[board]}), 350_000));
    create(&mut s, definition("Pref Width", "preferred_track_width_nm", json!({"boards":[board]}), 200_000));

    let reply = explain(&mut s, json!({"board":board,"mode":"live"}));
    let min_row = kind_row(&reply, "min_track_width_nm");
    let pref_row = kind_row(&reply, "preferred_track_width_nm");

    assert_eq!(min_row["status"], "resolved");
    assert_eq!(min_row["effective_value_nm"], 350_000);
    assert_eq!(min_row["entries"][0]["status"], "active");
    assert!(!min_row["conflicts"].as_array().unwrap().is_empty());

    assert_eq!(pref_row["status"], "conflict");
    assert_eq!(pref_row["effective_value_nm"], Value::Null);
    assert_eq!(pref_row["entries"][0]["status"], "conflicting");
    assert!(!pref_row["conflicts"].as_array().unwrap().is_empty());
}
