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
    let bottom_only = create(&mut s, definition("Bottom Clearance", "clearance_nm", json!({"net_classes":[power],"layer":bottom}), 900_000));
    let pair_rule = create(&mut s, definition("Pair Clearance", "clearance_nm", json!({"class_pair":[power, hv]}), 800_000));

    // 2. Layer-axis outranking on min_track_width_nm (all < outer group < top layer).
    let width_all = create(&mut s, definition("Width All", "min_track_width_nm", json!({"net_classes":[power]}), 200_000));
    let width_group = create(&mut s, definition("Width Outer", "min_track_width_nm", json!({"net_classes":[power],"layer_group":"outer"}), 250_000));
    let width_layer = create(&mut s, definition("Width Top", "min_track_width_nm", json!({"net_classes":[power],"layer":top}), 300_000));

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

    let live = explain(&mut s, json!({"board":board,"net":net,"layer":top,"mode":"live","include_non_matching":true}));

    // Read-only guarantee: project snapshot, revision and undo/redo history untouched.
    assert!(Arc::ptr_eq(&before_snap, &s.snapshot().unwrap()));
    assert_eq!((s.revision(), s.undo.len(), s.redo.len()), (before_rev, before_undo, before_redo));
    assert_eq!(live["revision"], before_rev);
    assert_eq!(live["class_pair_rules_excluded"], 1);
    assert_eq!(live["kinds"].as_array().unwrap().len(), RULE_KINDS.len());

    // Parity against `rules.inspect(resolve=...)` for every single one of the 11 RULE_KINDS.
    for kind in RULE_KINDS {
        let inspected = s.execute(INSPECT, &json!({"resolve":{"board":board,"net":net,"layer":top,"kind":kind.as_str(),"mode":"live"}})).unwrap();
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
    assert_eq!((&entry(bottom_only)["status"], &entry(bottom_only)["mismatches"]), (&json!("not_matching"), &json!(["layer"])));
    assert_eq!((&entry(pair_rule)["status"], &entry(pair_rule)["mismatches"]), (&json!("not_matching"), &json!(["class_pair"])));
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
    let full_set_entry = full_clearance["entries"].as_array().unwrap().iter().find(|e| e["id"] == set_rule.to_string()).unwrap();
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
    edit(&mut s, crate::board::zones::ADD_ZONE, json!({"board":board,"layer":bottom,"target":net_target,"points":zone_pts})).unwrap();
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
    assert!(matches!(s.execute(EXPLAIN, &json!({"board":board,"object":track_id,"net":net,"mode":"live"})), Err(CommandError::InvalidParams(_))));
    assert!(matches!(
        s.execute(EXPLAIN, &json!({"board":board,"object":track_id,"layer":bottom,"mode":"live"})),
        Err(CommandError::InvalidParams(_))
    ));
    assert!(matches!(s.execute(EXPLAIN, &json!({"board":board,"object":arc_id,"layer":top,"mode":"live"})), Err(CommandError::InvalidParams(_))));
    assert!(matches!(s.execute(EXPLAIN, &json!({"board":board,"object":zone_id,"layer":top,"mode":"live"})), Err(CommandError::InvalidParams(_))));
    let non_copper = view(&s).setup().unwrap().layers().iter().find(|l| l.purpose != LayerPurpose::Copper).unwrap().id;
    assert!(matches!(
        s.execute(EXPLAIN, &json!({"board":board,"object":via_id,"layer":non_copper,"mode":"live"})),
        Err(CommandError::InvalidParams(_))
    ));
    assert!(matches!(
        s.execute(EXPLAIN, &json!({"board":board,"object":Uuid::from_u128(0xdead_beef),"mode":"live"})),
        Err(CommandError::NotFound(_))
    ));
    assert!(matches!(s.execute(EXPLAIN, &json!({"board":board,"object":"footprint-999:1","mode":"live"})), Err(CommandError::NotFound(_))));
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

/// F1: A via with an inactive (retired) explicit net assignment is rejected as unresolved both on
/// its own and when touching an active-net pad, and attached routed copper on that island is also
/// rejected rather than silently adopting the active net's rules.
#[test]
fn explain_rejects_retired_via_alone_touching_pad_and_attached_copper() {
    let mut s = routed_fixture();
    let board = board_id(&s);
    let top = copper_layers(&s)[0];

    let (pad_address, pad_center) = {
        let v = view(&s);
        let fp = v.footprints().find(|fp| !fp.component.is_empty()).unwrap();
        let pad = fp.pads.iter().find(|p| p.net.is_some() && p.copper.is_some()).unwrap();
        (format!("{}:{}", fp.id, pad.number), pad.center)
    };
    let sig_class = class(&mut s, "ActiveSig");
    let _sig_net = assign_pad_to_classes(&mut s, &pad_address, &[sig_class]);
    create(&mut s, definition("Active Sig Clearance", "clearance_nm", json!({"net_classes":[sig_class]}), 333_000));

    // Create a schematic net label GND, promote it via an explicit via assignment, then retire it
    // by deleting the net label.
    edit(&mut s, crate::net_labels::ADD, json!({"name":"GND","style":"global","x_nm":-50_000_000,"y_nm":0})).unwrap();
    let gnd_label_id = s.project().unwrap().net_labels().iter().find(|label| label.name == "GND").unwrap().object_id();
    let registry = s.project().unwrap().inspect_net_registry().unwrap();
    let gnd_row = registry["nets"].as_array().unwrap().iter().find(|row| row["name"] == "GND").unwrap();
    let gnd_target = json!({"kind":"derived","anchor":gnd_row["anchor"]});
    let free = Point { x_nm: -30_000_000, y_nm: -30_000_000 };
    edit(&mut s, crate::ADD_VIA, json!({"board":board,"at":free,"target":gnd_target})).unwrap();
    let retired_via = view(&s).vias().last().unwrap().id;
    edit(&mut s, crate::net_labels::DELETE, json!({"id":gnd_label_id})).unwrap();
    assert_eq!(
        view(&s).inspect_vias().iter().find(|row| row["id"] == json!(retired_via)).unwrap()["net_state"],
        "retired",
        "via must carry a retired explicit net assignment"
    );

    // 1. Retired via alone must fail closed (never report unassigned).
    let alone = s.execute(EXPLAIN, &json!({"board":board,"object":retired_via,"mode":"live"}));
    assert!(matches!(alone, Err(CommandError::Unavailable(_))), "retired via alone must be rejected: {alone:?}");

    // 2. Move the retired via onto the active pad and attach a track segment to that island.
    let move_params = json!({"vias":[retired_via],"dx_nm":pad_center.x_nm - free.x_nm,"dy_nm":pad_center.y_nm - free.y_nm});
    edit(&mut s, crate::board::track::MOVE_TRACKS, move_params).unwrap();
    let track_end = Point { x_nm: pad_center.x_nm + 3_000_000, y_nm: pad_center.y_nm };
    edit(&mut s, crate::ADD_TRACKS, json!({"board":board,"layer":top,"width_nm":250_000,"points":[pad_center, track_end]})).unwrap();
    let attached_track = view(&s).tracks().last().unwrap().id;

    // Retired via touching the active pad, the attached track, and the pad itself must all refuse
    // instead of silently applying ActiveSig's 333k rule.
    for (label, target_obj) in [("retired via on pad", retired_via.to_string()), ("attached track", attached_track.to_string()), ("pad", pad_address)] {
        let err = s.execute(EXPLAIN, &json!({"board":board,"object":target_obj,"mode":"live"}));
        assert!(matches!(err, Err(CommandError::Unavailable(_))), "{label} must reject unresolved copper: {err:?}");
    }
}

/// F2: Pads without projected copper lands (boards lacking stack setup and legacy center-only
/// markers) resolve accepted net membership rather than reporting Unknown or Unassigned.
#[test]
fn explain_resolves_pads_without_projected_lands_and_center_only_markers() {
    use crate::{PLACE_FOOTPRINT, PLACE_SYMBOL, board::view::CopperLayers};

    // 1. Board without stack setup: physical pads have copper geometry but Unconfigured layers
    //    (so no projected copper land).
    let mut s = board_fixture();
    let board = board_id(&s);
    assert!(view(&s).setup().is_none(), "fresh board has no stack setup");
    edit(&mut s, PLACE_SYMBOL, json!({"definition":"resistor","x_nm":0,"y_nm":0})).unwrap();
    let sym1 = s.project().unwrap().symbols().last().unwrap().id();
    edit(&mut s, PLACE_SYMBOL, json!({"definition":"resistor","x_nm":20_000_000,"y_nm":0})).unwrap();
    let sym2 = s.project().unwrap().symbols().last().unwrap().id();
    edit(&mut s, crate::CONNECT_PINS, json!({"from":{"symbol":sym1,"terminal":"1"},"to":{"symbol":sym2,"terminal":"1"}})).unwrap();
    edit(&mut s, PLACE_FOOTPRINT, json!({"symbol":sym1,"definition":"resistor-0402","mapping":{"1":"1","2":"2"},"x_nm":0,"y_nm":0})).unwrap();
    edit(
        &mut s,
        PLACE_FOOTPRINT,
        json!({"symbol":sym2,"definition":crate::board::FOOTPRINT_DEFINITION,"pin_1_pad":1,"x_nm":10_000_000,"y_nm":0}),
    )
    .unwrap();

    // Assign the connected schematic net to a class and add a class-scoped rule.
    let target = {
        let project = s.project().unwrap();
        project.net_class_target_for_endpoint(project.sheet_target(), project.wires()[0].endpoints()[0]).unwrap().unwrap()
    };
    let cls = class(&mut s, "UnconfiguredClass");
    edit(&mut s, crate::nets::SET_CLASSES, json!({"target":target,"classes":[cls]})).unwrap();
    let net = s.project().unwrap().class_target(&target).unwrap().0.expect("expected persistent net");
    create(&mut s, definition("Unconfigured Pad Rule", "clearance_nm", json!({"net_classes":[cls]}), 320_000));

    let (unconfigured_pad, marker_pad) = {
        let v = view(&s);
        let fps: Vec<_> = v.footprints().collect();
        let physical = fps.iter().find(|fp| fp.definition == "resistor-0402").unwrap();
        let p_pad = physical.pads.iter().find(|p| p.number == "1").unwrap();
        assert!(p_pad.copper.is_some());
        assert!(matches!(p_pad.copper_layers, Some(CopperLayers::Unconfigured { .. })));
        assert!(p_pad.net_membership.is_some());

        let marker = fps.iter().find(|fp| fp.definition == crate::board::FOOTPRINT_DEFINITION).unwrap();
        let m_pad = marker.pads.iter().find(|p| p.number == "1").unwrap();
        assert!(m_pad.copper.is_none());
        assert!(m_pad.net_membership.is_some());
        (format!("{}:{}", physical.id, p_pad.number), format!("{}:{}", marker.id, m_pad.number))
    };

    for pad_address in [&unconfigured_pad, &marker_pad] {
        let reply = explain(&mut s, json!({"board":board,"object":pad_address,"mode":"live","kind":"clearance_nm"}));
        assert_eq!(reply["target"]["object_kind"], "pad", "{pad_address}: {reply:#}");
        assert_eq!(reply["target"]["net"], net.to_string(), "{pad_address}: {reply:#}");
        assert_eq!(reply["target"]["net_state"], "persistent", "{pad_address}: {reply:#}");
        assert_eq!(reply["target"]["net_classes"], json!([cls]), "{pad_address}: {reply:#}");
        assert_eq!(kind_row(&reply, "clearance_nm")["effective_value_nm"], 320_000, "{pad_address}: {reply:#}");
    }
}

/// F4: Filtering `rules.explain` by `kind` still returns full provenance (`source`, set revision,
/// display name and reason) for rules of other kinds participating in a cross-property conflict.
#[test]
fn explain_kind_filtered_conflicts_retain_related_rule_provenance() {
    let mut s = board_fixture();
    let board = board_id(&s);
    let set_id = create_set(&mut s, "Via Cap Set", json!({"max_via_diameter_nm": 700_000, "preferred_track_width_nm": 180_000}));

    let via_min = create(&mut s, definition("Inline Min Via", "min_via_diameter_nm", json!({"boards":[board]}), 800_000));
    let via_max = create(
        &mut s,
        json!({
            "name":"Named Max Via","kind":"max_via_diameter_nm","scope":{"boards":[board]},"rule_set":set_id,
            "priority":0,"enabled":{"live":true,"full":true}
        }),
    );
    let width_min = create(&mut s, definition("Inline Min Width", "min_track_width_nm", json!({"boards":[board]}), 350_000));
    let width_pref = create(
        &mut s,
        json!({
            "name":"Named Pref Width","kind":"preferred_track_width_nm","scope":{"boards":[board]},"rule_set":set_id,
            "priority":0,"enabled":{"live":true,"full":true}
        }),
    );

    // 1. Filtered to min_via_diameter_nm: related_rules supplies full provenance for Named Max Via.
    let filtered_min = explain(&mut s, json!({"board":board,"mode":"live","kind":"min_via_diameter_nm"}));
    assert_eq!(filtered_min["kinds"].as_array().unwrap().len(), 1);
    let min_row = kind_row(&filtered_min, "min_via_diameter_nm");
    assert_eq!(min_row["status"], "conflict");
    let related = min_row["related_rules"].as_array().expect("expected related_rules for cross-kind conflict");
    assert_eq!(related.len(), 1);
    assert_eq!(related[0]["id"], via_max.to_string());
    assert_eq!(related[0]["name"], "Named Max Via");
    assert_eq!(related[0]["kind"], "max_via_diameter_nm");
    assert_eq!(related[0]["value_nm"], 700_000);
    assert_eq!(related[0]["source"], json!({"kind":"rule_set","id":set_id,"revision":1,"name":"Via Cap Set"}));
    assert!(!related[0]["reason"].as_str().unwrap().is_empty());

    // Filtered to max_via_diameter_nm: related_rules supplies full provenance for Inline Min Via.
    let filtered_max = explain(&mut s, json!({"board":board,"mode":"live","kind":"max_via_diameter_nm"}));
    let max_related = kind_row(&filtered_max, "max_via_diameter_nm")["related_rules"].as_array().unwrap();
    assert_eq!(max_related.len(), 1);
    assert_eq!(max_related[0]["id"], via_min.to_string());
    assert_eq!(max_related[0]["source"], json!({"kind":"inline"}));

    // 2. Preference vs hard limit: both sides carry related_rules provenance when kind-filtered.
    let filtered_pref = explain(&mut s, json!({"board":board,"mode":"live","kind":"preferred_track_width_nm"}));
    let pref_row = kind_row(&filtered_pref, "preferred_track_width_nm");
    assert_eq!(pref_row["status"], "conflict");
    let pref_related = pref_row["related_rules"].as_array().unwrap();
    assert_eq!(pref_related.len(), 1);
    assert_eq!(pref_related[0]["id"], width_min.to_string());
    assert_eq!(pref_related[0]["kind"], "min_track_width_nm");
    assert_eq!(pref_related[0]["source"], json!({"kind":"inline"}));
    assert_eq!(pref_related[0]["status"], "active");

    let filtered_hard = explain(&mut s, json!({"board":board,"mode":"live","kind":"min_track_width_nm"}));
    let hard_row = kind_row(&filtered_hard, "min_track_width_nm");
    assert_eq!(hard_row["status"], "resolved");
    assert_eq!(hard_row["effective_value_nm"], 350_000);
    let hard_related = hard_row["related_rules"].as_array().unwrap();
    assert_eq!(hard_related.len(), 1);
    assert_eq!(hard_related[0]["id"], width_pref.to_string());
    assert_eq!(hard_related[0]["source"], json!({"kind":"rule_set","id":set_id,"revision":1,"name":"Via Cap Set"}));
    assert_eq!(hard_related[0]["status"], "conflicting");
}

/// F6: Uppercase valid UUIDs for tracks, arcs, vias and zones match lowercase UUIDs identically
/// and echo canonical lowercase spelling in `target.object`.
#[test]
fn explain_normalizes_uppercase_uuid_object_spelling() {
    let mut s = routed_fixture();
    let board = board_id(&s);
    let layers = copper_layers(&s);
    let top = layers[0];
    let bottom = layers[1];

    let (pad_address, pad_center) = {
        let v = view(&s);
        let fp = v.footprints().find(|fp| !fp.component.is_empty()).unwrap();
        let pad = fp.pads.iter().find(|p| p.net.is_some() && p.copper.is_some()).unwrap();
        (format!("{}:{}", fp.id, pad.number), pad.center)
    };
    let cls = class(&mut s, "CaseClass");
    let net = assign_pad_to_classes(&mut s, &pad_address, &[cls]);
    create(&mut s, definition("Case Clearance", "clearance_nm", json!({"net_classes":[cls]}), 295_000));

    let p2 = Point { x_nm: pad_center.x_nm + 2_000_000, y_nm: pad_center.y_nm };
    edit(&mut s, crate::ADD_TRACKS, json!({"board":board,"layer":top,"width_nm":250_000,"points":[pad_center, p2]})).unwrap();
    let track_id = view(&s).tracks().last().unwrap().id;

    let arc_id = Uuid::from_u128(0xabcd_ef01_2345_4000_8000_0000_0000_00ab);
    edit(
        &mut s,
        crate::board::arc::SET_ARCS,
        json!({"board":board,"arcs":[{"id":arc_id,"layer":bottom,"width_nm":250_000,"center":{"x_nm":30_000_000,"y_nm":30_000_000},"start":{"x_nm":32_000_000,"y_nm":30_000_000},"end":{"x_nm":30_000_000,"y_nm":32_000_000},"direction":"counterclockwise"}]}),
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
    edit(&mut s, crate::board::zones::ADD_ZONE, json!({"board":board,"layer":bottom,"target":net_target,"points":zone_pts})).unwrap();
    let zone_id = view(&s).zones().last().unwrap().id;

    for id in [track_id, arc_id, via_id, zone_id] {
        let lower = id.to_string();
        let upper = lower.to_uppercase();
        assert_ne!(lower, upper, "UUID must contain hex letters to exercise case normalization: {lower}");
        let lower_reply = explain(&mut s, json!({"board":board,"object":lower,"mode":"live"}));
        let upper_reply = explain(&mut s, json!({"board":board,"object":upper,"mode":"live"}));
        assert_eq!(upper_reply, lower_reply, "uppercase and lowercase UUID must return identical output for {lower}");
        assert_eq!(upper_reply["target"]["object"], lower, "target.object must be normalized to canonical lowercase");
    }
}

/// F7 & F8: Omitted `at`/`layer` dimensions are explicitly reported in `unevaluated_scope_dimensions`
/// when matching enabled rules constrain them, and empty kinds report `status: "no_rule"` with
/// `policy` always present (unlike `rules.inspect`, which omits `policy` without a match).
#[test]
fn explain_reports_unevaluated_dimensions_and_no_rule_contract() {
    let mut s = routed_fixture();
    let board = board_id(&s);
    let top = copper_layers(&s)[0];

    let p1 = Point { x_nm: 1_000_000, y_nm: 1_000_000 };
    let p2 = Point { x_nm: 4_000_000, y_nm: 1_000_000 };
    edit(&mut s, crate::ADD_TRACKS, json!({"board":board,"layer":top,"width_nm":250_000,"points":[p1, p2]})).unwrap();
    let track_id = view(&s).tracks().last().unwrap().id;

    let via_at = Point { x_nm: 10_000_000, y_nm: 10_000_000 };
    edit(&mut s, crate::ADD_VIA, json!({"board":board,"at":via_at})).unwrap();
    let via_id = view(&s).vias().last().unwrap().id;

    // 1. F8: Empty kind status is `no_rule` and `policy` is always present (whereas `rules.inspect` omits `policy`).
    let empty_explain = explain(&mut s, json!({"board":board,"object":track_id,"mode":"live","kind":"edge_clearance_nm"}));
    let empty_row = kind_row(&empty_explain, "edge_clearance_nm");
    assert_eq!(empty_row["status"], "no_rule");
    assert_eq!(empty_row["policy"], "stricter_minimum");
    assert_eq!(empty_row["level"], Value::Null);
    assert_eq!(empty_row["effective_value_nm"], Value::Null);
    assert_eq!(empty_row["combining"], false);
    assert_eq!(empty_row["active_rules"], json!([]));
    assert_eq!(empty_row["entries"], json!([]));
    assert_eq!(empty_row["conflicts"], json!([]));
    assert!(empty_explain.get("unevaluated_scope_dimensions").is_none());
    let empty_inspect = s.execute(INSPECT, &json!({"resolve":{"board":board,"layer":top,"kind":"edge_clearance_nm","mode":"live"}})).unwrap();
    assert!(empty_inspect.get("policy").is_none(), "rules.inspect omits policy when no rule matches");

    // 2. F7 (region-only rule on track without `at`).
    create(
        &mut s,
        definition(
            "Track Region Only",
            "clearance_nm",
            json!({"boards":[board],"object_kinds":["track"],"regions":[{"min":{"x_nm":0,"y_nm":0},"max":{"x_nm":5_000_000,"y_nm":5_000_000}}]}),
            360_000,
        ),
    );
    let track_without_at = explain(&mut s, json!({"board":board,"object":track_id,"mode":"live","kind":"clearance_nm"}));
    assert_eq!(kind_row(&track_without_at, "clearance_nm")["status"], "no_rule");
    let uneval = track_without_at["unevaluated_scope_dimensions"].as_array().expect("region must be flagged unevaluated");
    assert_eq!(uneval.len(), 1);
    assert_eq!(uneval[0]["dimension"], "region");
    assert_eq!(uneval[0]["rule_count"], 1);
    assert_eq!(uneval[0]["kinds"], json!(["clearance_nm"]));

    // Supplying `at` inside the region evaluates it and clears the unevaluated notice.
    let track_with_at = explain(&mut s, json!({"board":board,"object":track_id,"at":p1,"mode":"live","kind":"clearance_nm"}));
    assert_eq!(kind_row(&track_with_at, "clearance_nm")["effective_value_nm"], 360_000);
    assert!(track_with_at.get("unevaluated_scope_dimensions").is_none());

    // 3. F7 (layer-specific rule on through via without `layer`, with a board fallback).
    create(&mut s, definition("Via Board Fallback", "min_via_diameter_nm", json!({"boards":[board]}), 600_000));
    create(&mut s, definition("Via Top Layer", "min_via_diameter_nm", json!({"boards":[board],"layer":top}), 750_000));
    let via_without_layer = explain(&mut s, json!({"board":board,"object":via_id,"mode":"live","kind":"min_via_diameter_nm"}));
    assert_eq!(kind_row(&via_without_layer, "min_via_diameter_nm")["effective_value_nm"], 600_000);
    let via_uneval = via_without_layer["unevaluated_scope_dimensions"].as_array().expect("layer must be flagged unevaluated");
    assert_eq!(via_uneval.len(), 1);
    assert_eq!(via_uneval[0]["dimension"], "layer");
    assert_eq!(via_uneval[0]["rule_count"], 1);
    assert_eq!(via_uneval[0]["kinds"], json!(["min_via_diameter_nm"]));

    // Supplying `layer` evaluates the stricter layer rule and clears the unevaluated notice.
    let via_with_layer = explain(&mut s, json!({"board":board,"object":via_id,"layer":top,"mode":"live","kind":"min_via_diameter_nm"}));
    assert_eq!(kind_row(&via_with_layer, "min_via_diameter_nm")["effective_value_nm"], 750_000);
    assert!(via_with_layer.get("unevaluated_scope_dimensions").is_none());
}
