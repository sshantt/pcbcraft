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
    for (label, target_obj) in [("retired via on pad", retired_via.to_string()), ("attached track", attached_track.to_string()), ("pad", pad_address)]
    {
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
    edit(&mut s, PLACE_FOOTPRINT, json!({"symbol":sym2,"definition":crate::board::FOOTPRINT_DEFINITION,"pin_1_pad":1,"x_nm":10_000_000,"y_nm":0}))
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

/// F1: When equally ranked hard bounds combine and the stricter bound conflicts with another
/// dimension, weaker tied rules remain `less_restrictive` (not `conflicting`) in `entries`,
/// `warnings`, `conflicts` and kind-filtered `related_rules`, while `effective_value_nm` is
/// `null` and `active_rules` is empty. Covers both minima-vs-max and mirrored maxima-vs-min.
#[test]
fn explain_distinguishes_weaker_tied_bounds_from_conflicting_binding_inputs() {
    let mut s = board_fixture();
    let board = board_id(&s);

    // Case 1: equal-rank via diameter minima (600_000 weaker, 800_000 binding) vs maximum (700_000).
    let weak_min = create(&mut s, definition("Weak Min Via", "min_via_diameter_nm", json!({"boards":[board]}), 600_000));
    let strict_min = create(&mut s, definition("Strict Min Via", "min_via_diameter_nm", json!({"boards":[board]}), 800_000));
    let max_via = create(&mut s, definition("Max Via", "max_via_diameter_nm", json!({"boards":[board]}), 700_000));

    let min_reply = explain(&mut s, json!({"board":board,"mode":"live","kind":"min_via_diameter_nm"}));
    let min_row = kind_row(&min_reply, "min_via_diameter_nm");
    assert_eq!(min_row["status"], "conflict");
    assert_eq!(min_row["effective_value_nm"], Value::Null);
    assert_eq!(min_row["active_rules"], json!([]));
    assert_eq!(min_row["combining"], true);

    let min_entries = min_row["entries"].as_array().unwrap();
    let strict_entry = min_entries.iter().find(|e| e["id"] == strict_min.to_string()).unwrap();
    let weak_entry = min_entries.iter().find(|e| e["id"] == weak_min.to_string()).unwrap();
    assert_eq!(strict_entry["outcome"], "rejected");
    assert_eq!(strict_entry["status"], "conflicting");
    assert!(strict_entry["reason"].as_str().unwrap().contains("conflict"), "{strict_entry:#}");
    assert_eq!(weak_entry["outcome"], "rejected");
    assert_eq!(weak_entry["status"], "less_restrictive");
    assert!(weak_entry["reason"].as_str().unwrap().contains("800000"), "{weak_entry:#}");

    let min_warn = &min_row["warnings"].as_array().unwrap()[0]["contributors"].as_array().unwrap();
    assert_eq!(min_warn.iter().find(|c| c["id"] == strict_min.to_string()).unwrap()["status"], "active");
    assert_eq!(min_warn.iter().find(|c| c["id"] == weak_min.to_string()).unwrap()["status"], "less_restrictive");

    let min_conflict = &min_row["conflicts"].as_array().unwrap()[0]["contributors"].as_array().unwrap();
    assert_eq!(min_conflict.iter().find(|c| c["id"] == strict_min.to_string()).unwrap()["status"], "active");
    assert_eq!(min_conflict.iter().find(|c| c["id"] == weak_min.to_string()).unwrap()["status"], "less_restrictive");
    assert_eq!(min_conflict.iter().find(|c| c["id"] == max_via.to_string()).unwrap()["status"], "active");

    let max_reply = explain(&mut s, json!({"board":board,"mode":"live","kind":"max_via_diameter_nm"}));
    let max_related = kind_row(&max_reply, "max_via_diameter_nm")["related_rules"].as_array().unwrap();
    assert_eq!(max_related.iter().find(|r| r["id"] == strict_min.to_string()).unwrap()["status"], "active");
    assert_eq!(max_related.iter().find(|r| r["id"] == weak_min.to_string()).unwrap()["status"], "less_restrictive");

    // Case 2 (mirrored maxima): equal-rank via drill maxima (500_000 weaker, 300_000 binding) vs minimum (400_000).
    let weak_max = create(&mut s, definition("Weak Max Drill", "max_via_drill_nm", json!({"boards":[board]}), 500_000));
    let strict_max = create(&mut s, definition("Strict Max Drill", "max_via_drill_nm", json!({"boards":[board]}), 300_000));
    let min_drill = create(&mut s, definition("Min Drill", "min_via_drill_nm", json!({"boards":[board]}), 400_000));

    let drill_max_reply = explain(&mut s, json!({"board":board,"mode":"live","kind":"max_via_drill_nm"}));
    let drill_max_row = kind_row(&drill_max_reply, "max_via_drill_nm");
    assert_eq!(drill_max_row["status"], "conflict");
    assert_eq!(drill_max_row["effective_value_nm"], Value::Null);
    assert_eq!(drill_max_row["active_rules"], json!([]));
    assert_eq!(drill_max_row["combining"], true);

    let drill_entries = drill_max_row["entries"].as_array().unwrap();
    let strict_max_entry = drill_entries.iter().find(|e| e["id"] == strict_max.to_string()).unwrap();
    let weak_max_entry = drill_entries.iter().find(|e| e["id"] == weak_max.to_string()).unwrap();
    assert_eq!(strict_max_entry["outcome"], "rejected");
    assert_eq!(strict_max_entry["status"], "conflicting");
    assert_eq!(weak_max_entry["outcome"], "rejected");
    assert_eq!(weak_max_entry["status"], "less_restrictive");
    assert!(weak_max_entry["reason"].as_str().unwrap().contains("300000"), "{weak_max_entry:#}");

    let drill_warn = &drill_max_row["warnings"].as_array().unwrap()[0]["contributors"].as_array().unwrap();
    assert_eq!(drill_warn.iter().find(|c| c["id"] == strict_max.to_string()).unwrap()["status"], "active");
    assert_eq!(drill_warn.iter().find(|c| c["id"] == weak_max.to_string()).unwrap()["status"], "less_restrictive");

    let drill_conflict = &drill_max_row["conflicts"].as_array().unwrap()[0]["contributors"].as_array().unwrap();
    assert_eq!(drill_conflict.iter().find(|c| c["id"] == strict_max.to_string()).unwrap()["status"], "active");
    assert_eq!(drill_conflict.iter().find(|c| c["id"] == weak_max.to_string()).unwrap()["status"], "less_restrictive");
    assert_eq!(drill_conflict.iter().find(|c| c["id"] == min_drill.to_string()).unwrap()["status"], "active");

    let drill_min_reply = explain(&mut s, json!({"board":board,"mode":"live","kind":"min_via_drill_nm"}));
    let drill_min_related = kind_row(&drill_min_reply, "min_via_drill_nm")["related_rules"].as_array().unwrap();
    assert_eq!(drill_min_related.iter().find(|r| r["id"] == strict_max.to_string()).unwrap()["status"], "active");
    assert_eq!(drill_min_related.iter().find(|r| r["id"] == weak_max.to_string()).unwrap()["status"], "less_restrictive");
}

/// F3: Board-local net assignments on an isolated track and a standalone pad report
/// `net_state: "local"` without inventing a persistent UUID or matching schematic nets by name,
/// distinct from genuinely unassigned copper (`net_state: "unassigned"`).
#[test]
fn explain_distinguishes_board_local_nets_from_unassigned_and_persistent_copper() {
    use crate::board::local_nets::{LocalNets, Row as LocalRow};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let mut s = routed_fixture();
    let board = board_id(&s);
    let top = copper_layers(&s)[0];

    let (persistent_pad_address, persistent_net_name) = {
        let v = view(&s);
        let fp = v.footprints().find(|fp| !fp.component.is_empty()).unwrap();
        let pad = fp.pads.iter().find(|p| p.net.is_some() && p.copper.is_some()).unwrap();
        (format!("{}:{}", fp.id, pad.number), pad.net.clone().unwrap())
    };
    let cls = class(&mut s, "PersistentOnly");
    let _persistent_net = assign_pad_to_classes(&mut s, &persistent_pad_address, &[cls]);
    create(&mut s, definition("Board Clearance", "clearance_nm", json!({"boards":[board]}), 220_000));
    create(&mut s, definition("Class Clearance", "clearance_nm", json!({"net_classes":[cls]}), 410_000));

    // Place three isolated tracks far from existing footprints: local-assigned, colliding-name local, and unassigned.
    let add_track = |s: &mut Session, y_nm: i64| -> Uuid {
        let before: std::collections::BTreeSet<Uuid> = view(s).tracks().iter().map(|t| t.id).collect();
        edit(
            s,
            crate::ADD_TRACKS,
            json!({"board":board,"layer":top,"width_nm":250_000,"points":[{"x_nm":-45_000_000,"y_nm":y_nm},{"x_nm":-42_000_000,"y_nm":y_nm}]}),
        )
        .unwrap();
        view(s).tracks().iter().map(|t| t.id).find(|id| !before.contains(id)).unwrap()
    };
    let local_track = add_track(&mut s, -40_000_000);
    let colliding_local_track = add_track(&mut s, -45_000_000);
    let unassigned_track = add_track(&mut s, -50_000_000);

    // Add a standalone board-local footprint with pad 1 assigned to LOCAL_ASSIGNED and pad 2 unassigned.
    let mut project = s.snapshot().unwrap().as_ref().clone();
    let (local_pad_addr, unassigned_pad_addr) = {
        let b = Arc::make_mut(&mut project.board);
        let mut standalone = b.footprints()[0].clone();
        standalone.id = b.footprints().iter().map(|f| f.id).max().unwrap_or(0) + 1;
        standalone.component = 0;
        standalone.board_reference = Some("MH1".into());
        standalone.mapping = Some(BTreeMap::new());
        standalone.unconnected_pads = vec!["1".into(), "2".into()];
        standalone.x_nm = -60_000_000;
        standalone.y_nm = -60_000_000;
        let fp_id = standalone.id;
        b.append(standalone).unwrap();
        let rows = vec![
            LocalRow::Net { id: 1, name: "LOCAL_ASSIGNED".into() },
            LocalRow::Net { id: 2, name: persistent_net_name },
            LocalRow::Copper { object: local_track, net: 1 },
            LocalRow::Copper { object: colliding_local_track, net: 2 },
            LocalRow::Pad { footprint: fp_id, pad: "1".into(), net: 1 },
        ];
        b.local_nets = Arc::new(LocalNets::from_rows(rows, b).unwrap());
        (format!("footprint-{fp_id}:1"), format!("footprint-{fp_id}:2"))
    };
    s.open_snapshot(Arc::new(project));

    // Local track, colliding-name local track, and local pad all report `local` without a persistent UUID or class match.
    for obj in [local_track.to_string(), colliding_local_track.to_string(), local_pad_addr] {
        let reply = explain(&mut s, json!({"board":board,"object":obj,"mode":"live","kind":"clearance_nm"}));
        assert_eq!(reply["target"]["net_state"], "local", "{obj}: {reply:#}");
        assert!(reply["target"].get("net").is_none(), "local net must not invent a persistent UUID: {obj}: {reply:#}");
        assert_eq!(reply["target"]["net_classes"], json!([]), "{obj}: {reply:#}");
        assert_eq!(kind_row(&reply, "clearance_nm")["effective_value_nm"], 220_000, "{obj}: {reply:#}");
    }

    // Genuinely unassigned track and pad continue to report `unassigned`.
    for obj in [unassigned_track.to_string(), unassigned_pad_addr] {
        let reply = explain(&mut s, json!({"board":board,"object":obj,"mode":"live","kind":"clearance_nm"}));
        assert_eq!(reply["target"]["net_state"], "unassigned", "{obj}: {reply:#}");
        assert!(reply["target"].get("net").is_none(), "{obj}: {reply:#}");
        assert_eq!(kind_row(&reply, "clearance_nm")["effective_value_nm"], 220_000, "{obj}: {reply:#}");
    }
}

/// F4: Unprojectable compound pad geometry is refused identically by cold synchronous MCP
/// `rules.explain` and an independently warmed `AuthoredCopperPrep` snapshot (caching the same
/// error rather than silently returning an empty-material contact result).
#[test]
fn explain_and_incremental_prep_refuse_invalid_compound_pad_geometry() {
    use crate::board::{
        compound_pad::{Anchor, CompoundPad},
        definition::PadShape,
        track::AuthoredCopperPrep,
    };
    use std::sync::Arc;

    let mut s = routed_fixture();
    let board = board_id(&s);
    let top = copper_layers(&s)[0];
    let pad_center = view(&s).footprints().next().unwrap().pads[0].center;
    let p2 = Point { x_nm: pad_center.x_nm + 3_000_000, y_nm: pad_center.y_nm };
    edit(&mut s, crate::ADD_TRACKS, json!({"board":board,"layer":top,"width_nm":250_000,"points":[pad_center, p2]})).unwrap();
    let track_id = view(&s).tracks().last().unwrap().id;
    let target = view(&s).target;

    let mut corrupted = s.snapshot().unwrap().as_ref().clone();
    {
        let b = Arc::make_mut(&mut corrupted.board);
        let key = b.footprints()[0].key().unwrap();
        let def = Arc::make_mut(b.definitions.get_mut(&key).unwrap());
        def.pads[0].shape = PadShape::Compound {
            geometry: Arc::new(CompoundPad { anchor: Anchor::Rectangle, primitives: Vec::new() }),
            offset_nm: 0,
            paste_anchor_height_nm: None,
        };
    }

    let fresh_snapshot = |project: &crate::Project| -> Arc<crate::Project> {
        let mut copy = project.clone();
        copy.authored_copper = Default::default();
        let snap = Arc::new(copy);
        assert!(!snap.has_cached_authored_copper(), "fresh snapshot must start with an empty authored copper cache");
        snap
    };

    // 1. Cold synchronous path (MCP) on its own independent snapshot cache.
    let mut cold_session = Session::default();
    cold_session.open_snapshot(fresh_snapshot(&corrupted));
    let cold_err = cold_session
        .execute(EXPLAIN, &json!({"board":board,"object":track_id,"mode":"live","kind":"clearance_nm"}))
        .expect_err("cold MCP rules.explain must refuse unprojectable compound pad");
    let CommandError::Unavailable(cold_msg) = cold_err else {
        panic!("expected Unavailable for cold MCP path, got {cold_err:?}");
    };
    assert!(cold_msg.contains("Compound material"), "unexpected cold error: {cold_msg}");

    // 2. Independently warmed incremental path (Properties inspector `AuthoredCopperPrep`).
    let mut warm_session = Session::default();
    warm_session.open_snapshot(fresh_snapshot(&corrupted));
    let snapshot = warm_session.snapshot().unwrap();
    let mut prep = AuthoredCopperPrep::new(Arc::clone(&snapshot), target);
    let mut steps = 0usize;
    while !prep.step(16) {
        assert!(prep.last_step_units() <= 16);
        steps += 1;
        assert!(steps < 10_000, "incremental prep did not converge");
    }
    assert!(prep.total_units() > 0, "independently warmed snapshot must run incremental prep rather than sharing cold cache");
    assert!(snapshot.has_cached_authored_copper(), "error must be cached on snapshot");
    let warm_err = warm_session
        .execute(EXPLAIN, &json!({"board":board,"object":track_id,"mode":"live","kind":"clearance_nm"}))
        .expect_err("warmed inspector snapshot must refuse unprojectable compound pad identically");
    let CommandError::Unavailable(warm_msg) = warm_err else {
        panic!("expected Unavailable for warmed path, got {warm_err:?}");
    };
    assert_eq!(warm_msg, cold_msg, "cold MCP and warmed inspector must cache and report the exact same geometry error");
}

/// F5: `AuthoredCopperPrep::step(budget)` enforces a single shared per-step work budget across
/// every phase and phase transition — both below `PAIRWISE_BELOW` (60-pad footprint + 20 tracks
/// transitioning from routed to pad walk) and above `PAIRWISE_BELOW` (large indexed board setup,
/// `PairIndex::from_bounds_async`, walks, and finalization) — and matches synchronous memberships.
#[test]
fn authored_copper_prep_strictly_bounds_step_units_across_transitions_and_large_indexed_boards() {
    use crate::board::track::AuthoredCopperPrep;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    // --- Part A: 60-land footprint + 20 tracks (< PAIRWISE_BELOW = 128), budget = 2048. ---
    let mut s = routed_fixture();
    let board = board_id(&s);
    let top = copper_layers(&s)[0];
    let target = view(&s).target;
    for i in 0..20_i64 {
        let y = 10_000_000 + i * 1_000_000;
        edit(
            &mut s,
            crate::ADD_TRACKS,
            json!({"board":board,"layer":top,"width_nm":250_000,"points":[{"x_nm":0,"y_nm":y},{"x_nm":5_000_000,"y_nm":y}]}),
        )
        .unwrap();
    }
    let mut sixty_project = s.snapshot().unwrap().as_ref().clone();
    {
        let b = Arc::make_mut(&mut sixty_project.board);
        let src_key = b.footprints()[0].key().unwrap();
        let mut def = (*b.definitions.get(&src_key).unwrap()).as_ref().clone();
        let template = def.pads[0].clone();
        def.id = "bga-60-test".into();
        def.pads = (1..=60)
            .map(|n| {
                let mut pad = template.clone();
                pad.number = n.to_string();
                pad.center = Point { x_nm: (n as i64) * 1_000_000, y_nm: -25_000_000 };
                pad
            })
            .collect();
        let new_key = (def.library.clone(), def.id.clone(), def.revision);
        b.definitions.insert(new_key, Arc::new(def));
        let mut fp = b.footprints()[0].clone();
        fp.id = b.footprints().iter().map(|f| f.id).max().unwrap_or(0) + 1;
        fp.component = 0;
        fp.board_reference = Some("U60".into());
        fp.definition = "bga-60-test".into();
        fp.mapping = Some(BTreeMap::new());
        fp.unconnected_pads = (1..=60).map(|n| n.to_string()).collect();
        fp.x_nm = 0;
        fp.y_nm = -25_000_000;
        b.append(fp).unwrap();
    }

    let fresh_snapshot = |project: &crate::Project| -> Arc<crate::Project> {
        let mut copy = project.clone();
        copy.authored_copper = Default::default();
        let snap = Arc::new(copy);
        assert!(!snap.has_cached_authored_copper(), "fresh snapshot must start cold");
        snap
    };

    let sync_snap = fresh_snapshot(&sixty_project);
    let sync_memberships = sync_snap.authored_copper_memberships(sync_snap.board_view(target).unwrap()).unwrap();

    let inc_snap = fresh_snapshot(&sixty_project);
    let mut prep = AuthoredCopperPrep::new(Arc::clone(&inc_snap), target);
    assert!(!prep.step(0), "zero budget must do no work and not complete");
    assert_eq!(prep.last_step_units(), 0);
    // Step 1 with budget=2048 must NOT complete both routed (1430+) and pad (1890+) walks in one step.
    assert!(!prep.step(2048), "60-land + 20-track transition must yield before exceeding 2048 units");
    assert!(prep.last_step_units() <= 2048);
    let mut steps = 1usize;
    while !prep.step(2048) {
        assert!(prep.last_step_units() <= 2048, "step exceeded 2048 budget: {}", prep.last_step_units());
        steps += 1;
        assert!(steps < 1000);
    }
    assert!(prep.last_step_units() <= 2048);
    steps += 1;
    assert!(steps >= 2, "expected multiple bounded steps across routed->pad transition, got {steps}");
    assert!(prep.total_units() > 3320, "expected aggregate units across all phases > 3320, got {}", prep.total_units());
    let inc_memberships = inc_snap.authored_copper_memberships(inc_snap.board_view(target).unwrap()).unwrap();
    assert_eq!(*inc_memberships, *sync_memberships, "incremental prep must match synchronous memberships identically");

    // --- Part B: Large indexed board (>= PAIRWISE_BELOW = 128), tiny budget = 32. ---
    let mut s_large = routed_fixture();
    let board_large = board_id(&s_large);
    let top_large = copper_layers(&s_large)[0];
    let target_large = view(&s_large).target;
    for i in 0..150_i64 {
        let y = 10_000_000 + i * 500_000;
        edit(
            &mut s_large,
            crate::ADD_TRACKS,
            json!({"board":board_large,"layer":top_large,"width_nm":250_000,"points":[{"x_nm":0,"y_nm":y},{"x_nm":4_000_000,"y_nm":y}]}),
        )
        .unwrap();
    }
    for i in 0..10_i64 {
        let at = Point { x_nm: 2_000_000, y_nm: 10_000_000 + i * 500_000 };
        edit(&mut s_large, crate::ADD_VIA, json!({"board":board_large,"at":at})).unwrap();
    }
    let large_project = s_large.snapshot().unwrap().as_ref().clone();
    let sync_large = fresh_snapshot(&large_project);
    let sync_large_mem = sync_large.authored_copper_memberships(sync_large.board_view(target_large).unwrap()).unwrap();

    let inc_large = fresh_snapshot(&large_project);
    let mut prep_large = AuthoredCopperPrep::new(Arc::clone(&inc_large), target_large);
    let mut large_steps = 0usize;
    loop {
        let done = prep_large.step(32);
        assert!(prep_large.last_step_units() <= 32, "indexed step exceeded 32-unit budget: {}", prep_large.last_step_units());
        large_steps += 1;
        if done {
            break;
        }
        assert!(large_steps < 50_000, "large indexed prep did not converge");
    }
    assert!(large_steps > 100, "expected large indexed setup, PairIndex, walks and finalization to span >100 32-unit steps, got {large_steps}");
    let inc_large_mem = inc_large.authored_copper_memberships(inc_large.board_view(target_large).unwrap()).unwrap();
    assert_eq!(*inc_large_mem, *sync_large_mem, "indexed incremental prep must match synchronous memberships identically");
}

/// F1: Filtering `rules.explain` by `kind` still surfaces omitted `at` (region) and `layer`
/// scope dimensions for cross-kind conflict partners so callers are never misled into thinking
/// a preference or bound is conflict-free when an unevaluated partner rule can invalidate it.
#[test]
fn explain_kind_filter_surfaces_cross_kind_unevaluated_scope_dimensions() {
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

    // 1. Track: board preferred_track_width_nm (200k) + region-only min_track_width_nm (350k).
    create(&mut s, definition("Board Pref Width", "preferred_track_width_nm", json!({"boards":[board]}), 200_000));
    create(
        &mut s,
        definition(
            "Region Min Width",
            "min_track_width_nm",
            json!({"boards":[board],"object_kinds":["track"],"regions":[{"min":{"x_nm":0,"y_nm":0},"max":{"x_nm":5_000_000,"y_nm":5_000_000}}]}),
            350_000,
        ),
    );

    // Filtered query for preferred_track_width_nm WITHOUT `at` must still flag the unevaluated region min_track_width_nm.
    let without_at = explain(&mut s, json!({"board":board,"object":track_id,"mode":"live","kind":"preferred_track_width_nm"}));
    assert_eq!(kind_row(&without_at, "preferred_track_width_nm")["effective_value_nm"], 200_000);
    let uneval = without_at["unevaluated_scope_dimensions"].as_array().expect("region notice must appear on filtered preferred_track_width_nm");
    assert_eq!(uneval.len(), 1);
    assert_eq!(uneval[0]["dimension"], "region");
    assert_eq!(uneval[0]["rule_count"], 1);
    assert_eq!(uneval[0]["kinds"], json!(["min_track_width_nm"]));

    // Supplying `at` inside the region clears the notice and turns preferred_track_width_nm into an explicit conflict.
    let with_at = explain(&mut s, json!({"board":board,"object":track_id,"at":p1,"mode":"live","kind":"preferred_track_width_nm"}));
    assert!(with_at.get("unevaluated_scope_dimensions").is_none());
    let pref_row = kind_row(&with_at, "preferred_track_width_nm");
    assert_eq!(pref_row["status"], "conflict");
    assert_eq!(pref_row["effective_value_nm"], Value::Null);
    assert!(!pref_row["conflicts"].as_array().unwrap().is_empty());
    assert!(
        pref_row["related_rules"].as_array().unwrap().iter().any(|r| r["kind"] == "min_track_width_nm" && r["value_nm"] == 350_000),
        "related_rules must include the region min_track_width_nm counterpart: {pref_row:#}"
    );

    // Unrelated kind (`clearance_nm`) has no cross-kind relationship with `min_track_width_nm`, so no spurious notice.
    let unrelated = explain(&mut s, json!({"board":board,"object":track_id,"mode":"live","kind":"clearance_nm"}));
    assert!(unrelated.get("unevaluated_scope_dimensions").is_none(), "unrelated clearance_nm should not flag min_track_width_nm: {unrelated:#}");

    // 2. Via: board preferred_via_diameter_nm (500k) and max_via_diameter_nm (600k) + layer-only min_via_diameter_nm (750k) on top.
    create(&mut s, definition("Board Pref Via", "preferred_via_diameter_nm", json!({"boards":[board]}), 500_000));
    create(&mut s, definition("Board Max Via", "max_via_diameter_nm", json!({"boards":[board]}), 600_000));
    create(&mut s, definition("Top Min Via", "min_via_diameter_nm", json!({"boards":[board],"layer":top}), 750_000));

    for filtered_kind in ["preferred_via_diameter_nm", "max_via_diameter_nm"] {
        let without_layer = explain(&mut s, json!({"board":board,"object":via_id,"mode":"live","kind":filtered_kind}));
        let layer_uneval = without_layer["unevaluated_scope_dimensions"]
            .as_array()
            .unwrap_or_else(|| panic!("layer notice must appear on filtered {filtered_kind}: {without_layer:#}"));
        assert_eq!(layer_uneval.len(), 1);
        assert_eq!(layer_uneval[0]["dimension"], "layer");
        assert_eq!(layer_uneval[0]["rule_count"], 1);
        assert_eq!(layer_uneval[0]["kinds"], json!(["min_via_diameter_nm"]));

        let with_layer = explain(&mut s, json!({"board":board,"object":via_id,"layer":top,"mode":"live","kind":filtered_kind}));
        assert!(with_layer.get("unevaluated_scope_dimensions").is_none());
        let row = kind_row(&with_layer, filtered_kind);
        assert_eq!(row["status"], "conflict", "{filtered_kind} must conflict once top layer is supplied: {row:#}");
        assert_eq!(row["effective_value_nm"], Value::Null);
        assert!(
            row["related_rules"].as_array().unwrap().iter().any(|r| r["kind"] == "min_via_diameter_nm" && r["value_nm"] == 750_000),
            "related_rules must include the layer min_via_diameter_nm counterpart: {row:#}"
        );
    }
}

/// F2: Both synchronous `authored_copper_memberships` and cooperative `AuthoredCopperPrep` must
/// propagate `FootprintView::pad_copper_error` instead of falling back to partial base-pad geometry.
/// Verified with disconnected pad-owned copper artwork and a trace meeting only that failed artwork,
/// checking both the pad and the trace on independent cold and incrementally warmed snapshots.
#[test]
fn explain_and_incremental_prep_refuse_failed_pad_copper_artwork() {
    use crate::{
        board::{
            definition::USER_ARTWORK_FORMAT,
            track::AuthoredCopperPrep,
            user_artwork::{Artwork, CopperOwner, LayerRef, LocalSide},
        },
        library_graphics::{Fill, Geometry, Graphic},
    };
    use std::sync::Arc;

    let mut s = routed_fixture();
    let board = board_id(&s);
    let top = copper_layers(&s)[0];
    let target = view(&s).target;

    // Pick the first placed footprint and route a trace that meets ONLY the disconnected artwork
    // rectangle ([0, 5mm]..[500um, 5.5mm] in footprint-local coordinates), not the base pad land.
    let (fp_id, pad_addr, art_world_start, art_world_end) = {
        let project = s.project().unwrap();
        let fp = &project.board.footprints()[0];
        let id = format!("footprint-{}", fp.id);
        let start = fp.point(Point { x_nm: 250_000, y_nm: 5_250_000 });
        let end = fp.point(Point { x_nm: 250_000, y_nm: 8_000_000 });
        (id.clone(), format!("{id}:1"), start, end)
    };
    edit(&mut s, crate::ADD_TRACKS, json!({"board":board,"layer":top,"width_nm":250_000,"points":[art_world_start, art_world_end]})).unwrap();
    let trace_id = view(&s).tracks().last().unwrap().id;

    let mut broken = s.snapshot().unwrap().as_ref().clone();
    {
        let physical = Arc::make_mut(&mut broken.board);
        let key = physical.footprints()[0].key().unwrap();
        let definition = Arc::make_mut(physical.definitions.get_mut(&key).unwrap());
        definition.format = USER_ARTWORK_FORMAT.into();
        definition.layer_artwork.push(Artwork::Shape {
            layer: LayerRef::Copper { side: LocalSide::Mounting, owner: CopperOwner::Pad { number: "1".into() } },
            shape: Graphic {
                geometry: Geometry::Rectangle { min: Point { x_nm: 0, y_nm: 5_000_000 }, max: Point { x_nm: 500_000, y_nm: 5_500_000 } },
                stroke_nm: 0,
                fill: Fill::Solid,
            },
        });
    }
    let expected = broken
        .board_view(target)
        .unwrap()
        .footprint(&fp_id)
        .unwrap()
        .pad_copper_error
        .expect("disconnected pad artwork must produce pad_copper_error");
    assert!(expected.contains("pad 1: the artwork and pad land must form one connected copper region"), "{expected}");

    let fresh_snapshot = |project: &crate::Project| -> Arc<crate::Project> {
        let mut copy = project.clone();
        copy.authored_copper = Default::default();
        let snap = Arc::new(copy);
        assert!(!snap.has_cached_authored_copper());
        snap
    };

    // 1. Cold synchronous MCP path on an independent snapshot: both trace and pad must refuse identically.
    let mut cold = Session::default();
    cold.open_snapshot(fresh_snapshot(&broken));
    for obj in [trace_id.to_string(), pad_addr.clone()] {
        let err = cold
            .execute(EXPLAIN, &json!({"board":board,"object":obj,"mode":"live","kind":"clearance_nm"}))
            .expect_err("cold rules.explain must refuse failed pad copper artwork");
        assert!(matches!(err, CommandError::Unavailable(ref msg) if msg == &expected), "object {obj}: {err:?}");
    }
    assert!(cold.snapshot().unwrap().has_cached_authored_copper(), "cold path must cache the pad_copper_error");

    // 2. Independently warmed incremental AuthoredCopperPrep path: both pad and trace must refuse identically.
    let mut warm = Session::default();
    warm.open_snapshot(fresh_snapshot(&broken));
    let snap = warm.snapshot().unwrap();
    let mut prep = AuthoredCopperPrep::new(Arc::clone(&snap), target);
    let mut steps = 0usize;
    while !prep.step(16) {
        assert!(prep.last_step_units() <= 16);
        steps += 1;
        assert!(steps < 10_000, "incremental prep did not converge");
    }
    assert!(snap.has_cached_authored_copper(), "warm path must cache the pad_copper_error");
    for obj in [pad_addr, trace_id.to_string()] {
        let err = warm
            .execute(EXPLAIN, &json!({"board":board,"object":obj,"mode":"live","kind":"clearance_nm"}))
            .expect_err("warmed rules.explain must refuse failed pad copper artwork");
        assert!(matches!(err, CommandError::Unavailable(ref msg) if msg == &expected), "object {obj}: {err:?}");
    }
}

/// F3: `DirectPadTies::capture_async`, pad preflight (`explain_prep_needed`), and warm pad
/// `rules.explain` never rebuild `terminal_net_index` synchronously on an accepted board with
/// multiple placed net ties.
#[test]
fn authored_copper_prep_and_pad_preflight_avoid_synchronous_terminal_index_rebuilds() {
    use crate::{
        board::{
            definition::USER_ARTWORK_FORMAT,
            pad_groups::Group,
            track::AuthoredCopperPrep,
            update::{COOPERATIVE_TERMINAL_VISITS, INITIALIZE_BASELINE, TERMINAL_NET_INDEX_BUILDS},
            user_artwork::{Artwork, CopperOwner, LayerRef, LocalSide},
        },
        library_graphics::{Fill, Geometry, Graphic},
    };
    use std::sync::Arc;

    let mut s = routed_fixture();
    let board = board_id(&s);
    // Add extra schematic components and accepted baseline terminals so any hidden terminal index
    // rebuild would be large and unmistakably counted.
    for i in 0..8_i64 {
        edit(&mut s, crate::PLACE_RESISTOR, json!({"x_nm": 100_000_000 + i * 25_400_000, "y_nm": 50_000_000})).unwrap();
    }
    edit(&mut s, INITIALIZE_BASELINE, json!({"board":board})).unwrap();
    assert!(s.project().unwrap().board.baseline.is_some(), "fixture must carry an accepted baseline");

    let target = view(&s).target;
    let projected_pad_addr = {
        let v = view(&s);
        let fp = v.footprints().next().unwrap();
        format!("{}:{}", fp.id, fp.pads[0].number)
    };

    // Clone the snapshot and add 6 placed net-tie footprints backed by a net-tie definition.
    let mut tied_project = s.snapshot().unwrap().as_ref().clone();
    {
        let physical = Arc::make_mut(&mut tied_project.board);
        let src_key = physical.footprints()[0].key().unwrap();
        let mut def = (*physical.definitions.get(&src_key).unwrap()).as_ref().clone();
        def.id = "net-tie-test".into();
        def.format = USER_ARTWORK_FORMAT.into();
        let p0 = def.pads[0].center;
        let p1 = def.pads[1].center;
        let min = Point { x_nm: p0.x_nm.min(p1.x_nm), y_nm: p0.y_nm.min(p1.y_nm) - 100_000 };
        let max = Point { x_nm: p0.x_nm.max(p1.x_nm), y_nm: p0.y_nm.max(p1.y_nm) + 100_000 };
        def.net_ties = vec![Group { id: "tie".into(), pads: vec![def.pads[0].number.clone(), def.pads[1].number.clone()] }];
        def.layer_artwork.push(Artwork::Shape {
            layer: LayerRef::Copper { side: LocalSide::Mounting, owner: CopperOwner::NetTie { id: "tie".into() } },
            shape: Graphic { geometry: Geometry::Rectangle { min, max }, stroke_nm: 0, fill: Fill::Solid },
        });
        let tie_key = (def.library.clone(), def.id.clone(), def.revision);
        physical.definitions.insert(tie_key, Arc::new(def));
        let base_id = physical.footprints().iter().map(|f| f.id).max().unwrap_or(0) + 1;
        for (i, next_id) in (0..6_i64).zip(base_id..) {
            let mut fp = physical.footprints()[0].clone();
            fp.id = next_id;
            fp.component = 0;
            fp.board_reference = Some(format!("NT{}", i + 1));
            fp.definition = "net-tie-test".into();
            fp.mapping = Some(std::collections::BTreeMap::new());
            fp.unconnected_pads = vec!["1".into(), "2".into()];
            fp.x_nm = -40_000_000 + i * 10_000_000;
            fp.y_nm = -40_000_000;
            physical.append(fp).unwrap();
        }
    }

    let fresh_snapshot = |project: &crate::Project| -> Arc<crate::Project> {
        let mut copy = project.clone();
        copy.authored_copper = Default::default();
        Arc::new(copy)
    };

    // 1. Cooperative prep + repeated pending pad preflight frames must trigger ZERO synchronous
    //    terminal index builds and strictly bound per-step cooperative terminal visits.
    let inc_snap = fresh_snapshot(&tied_project);
    let mut warm_session = Session::default();
    warm_session.open_snapshot(Arc::clone(&inc_snap));

    TERMINAL_NET_INDEX_BUILDS.with(|c| c.set(0));
    COOPERATIVE_TERMINAL_VISITS.with(|c| c.set(0));
    let mut prep = AuthoredCopperPrep::new(Arc::clone(&inc_snap), target);
    let mut steps = 0usize;
    loop {
        // Simulate Properties checking explain_prep_needed on every pending frame for a projected pad.
        let needed = inc_snap.explain_prep_needed(board, &projected_pad_addr);
        assert_eq!(needed, Some(ExplainPrepKind::FullCopper));
        assert_eq!(
            TERMINAL_NET_INDEX_BUILDS.with(|c| c.get()),
            0,
            "pad preflight must never synchronously rebuild terminal_net_index on pending frame {steps}"
        );

        let visits_before = COOPERATIVE_TERMINAL_VISITS.with(|c| c.get());
        let done = prep.step(8);
        let visits_after = COOPERATIVE_TERMINAL_VISITS.with(|c| c.get());
        assert_eq!(
            TERMINAL_NET_INDEX_BUILDS.with(|c| c.get()),
            0,
            "cooperative prep with 6 net-tie placements must never synchronously rebuild terminal_net_index (step {steps})"
        );
        assert!(visits_after - visits_before <= 8, "cooperative terminal visits exceeded 8-unit budget on step {steps}");
        steps += 1;
        if done {
            break;
        }
        assert!(steps < 50_000, "tied-board prep did not converge");
    }
    assert!(COOPERATIVE_TERMINAL_VISITS.with(|c| c.get()) > 0, "expected cooperative baseline terminal visits");
    assert_eq!(inc_snap.explain_prep_needed(board, &projected_pad_addr), None);

    // Warm pad lookups across Live and Full modes must do ZERO terminal index builds and ZERO terminal visits.
    let visits_after_prep = COOPERATIVE_TERMINAL_VISITS.with(|c| c.get());
    for mode in ["live", "full"] {
        let reply = warm_session.execute(EXPLAIN, &json!({"board":board,"object":projected_pad_addr,"mode":mode})).unwrap();
        assert_eq!(reply["target"]["object"], projected_pad_addr);
    }
    assert_eq!(TERMINAL_NET_INDEX_BUILDS.with(|c| c.get()), 0);
    assert_eq!(COOPERATIVE_TERMINAL_VISITS.with(|c| c.get()), visits_after_prep);

    // 2. Compare memberships against an independently evaluated synchronous snapshot (also zero sync rebuilds).
    let sync_snap = fresh_snapshot(&tied_project);
    TERMINAL_NET_INDEX_BUILDS.with(|c| c.set(0));
    let sync_mem = sync_snap.authored_copper_memberships(sync_snap.board_view(target).unwrap()).unwrap();
    assert_eq!(TERMINAL_NET_INDEX_BUILDS.with(|c| c.get()), 0, "synchronous authored_copper_memberships must reuse prepared terminal_nets");
    let inc_mem = inc_snap.authored_copper_memberships(inc_snap.board_view(target).unwrap()).unwrap();
    assert_eq!(*inc_mem, *sync_mem);
}

/// F4: On a board with a populated accepted net registry, an explicit via assignment and an
/// attached track, `AuthoredCopperPrep` builds the identity graph, intent and membership authority
/// cooperatively (bounding actual `GRAPH_BUILDER_STEPS` and `COOPERATIVE_TERMINAL_VISITS` per step,
/// with zero `SYNC_GRAPH_BUILDS` or `TERMINAL_NET_INDEX_BUILDS`), and subsequent warm `rules.explain`
/// queries — including Live/Full mode changes and fallback pads — perform zero graph or terminal rebuilds.
#[test]
fn authored_copper_prep_and_warm_explain_bound_graph_and_terminal_work_with_assigned_via_and_registry() {
    use crate::{
        board::{
            track::AuthoredCopperPrep,
            update::{COOPERATIVE_TERMINAL_VISITS, INITIALIZE_BASELINE, TERMINAL_NET_INDEX_BUILDS},
        },
        nets::{GRAPH_BUILDER_STEPS, SYNC_GRAPH_BUILDS},
    };
    use std::sync::Arc;

    let mut s = crate::board::ratsnest::tests::fixture();
    let symbols: Vec<_> = s.project().unwrap().symbols().iter().map(|symbol| symbol.id()).collect();
    edit(&mut s, crate::CONNECT_PINS, json!({"from":{"symbol":symbols[1],"terminal":"2"},"to":{"symbol":symbols[2],"terminal":"2"}})).unwrap();
    edit(&mut s, crate::INITIALIZE_BOARD_SETUP, json!({"copper_layers":2,"resolve_existing_footprints":true})).unwrap();
    let board = board_id(&s);
    let top = copper_layers(&s)[0];
    let target = view(&s).target;

    // Populate a sizeable accepted schematic & persistent net registry (24 distinct named nets).
    let def_0402 = crate::board::definition::basic_components("resistor-0402").unwrap();
    let mut created_net_ids = Vec::new();
    for i in 0..24_i64 {
        let x = 100_000_000 + (i % 6) * 35_000_000;
        let y = 50_000_000 + (i / 6) * 35_000_000;
        edit(&mut s, crate::PLACE_RESISTOR, json!({"x_nm": x, "y_nm": y})).unwrap();
        let (sym_id, component, pin_pos) = {
            let project = s.project().unwrap();
            let sym = project.symbols().last().unwrap();
            (sym.id(), sym.component, project.terminal_position(sym.terminals()[0]).unwrap())
        };
        let label_name = format!("REG_NET_{i}");
        edit(&mut s, crate::net_labels::ADD, json!({"name": label_name, "style": "local", "x_nm": pin_pos.x_nm, "y_nm": pin_pos.y_nm})).unwrap();
        if i < 23 {
            edit(
                &mut s,
                crate::board::assignment::ASSIGN_FOOTPRINT,
                json!({
                    "component": format!("component-{component}"),
                    "library": def_0402.library,
                    "definition": def_0402.id,
                    "definition_revision": def_0402.revision,
                    "mapping": {"1": "1", "2": "2"}
                }),
            )
            .unwrap();
        } else {
            // Place a legacy center-only marker for the last extra schematic resistor BEFORE
            // initializing the accepted board baseline so its pad carries an accepted persistent
            // net without projected copper lands.
            edit(
                &mut s,
                crate::PLACE_FOOTPRINT,
                json!({"symbol":sym_id,"definition":crate::board::FOOTPRINT_DEFINITION,"pin_1_pad":1,"x_nm":-35_000_000,"y_nm":-35_000_000}),
            )
            .unwrap();
        }
    }
    let registry = s.project().unwrap().inspect_net_registry().unwrap();
    let rows = registry["nets"].as_array().unwrap().clone();
    for row in &rows {
        if row["name"].as_str().is_some_and(|name| name.starts_with("REG_NET_")) {
            edit(&mut s, crate::nets::PROMOTE, json!({"anchor": row["anchor"]})).unwrap();
        }
    }
    let promoted = s.project().unwrap().inspect_net_registry().unwrap();
    let mut legacy_net = None;
    for row in promoted["nets"].as_array().unwrap() {
        if let Some(id_str) = row["id"].as_str()
            && row["name"].as_str().is_some_and(|name| name.starts_with("REG_NET_"))
        {
            let id = Uuid::parse_str(id_str).unwrap();
            if row["name"] == "REG_NET_23" {
                legacy_net = Some(id);
            }
            created_net_ids.push(id);
        }
    }
    assert!(created_net_ids.len() >= 24, "expected >=24 persistent registry nets, got {}", created_net_ids.len());
    let legacy_net = legacy_net.expect("expected promoted REG_NET_23 for legacy marker");

    let legacy_pad_addr = {
        let v = view(&s);
        let marker = v.footprints().find(|fp| fp.definition == crate::board::FOOTPRINT_DEFINITION).unwrap();
        format!("{}:1", marker.id)
    };

    // Initialize an accepted board baseline (adopting the legacy marker alongside physical footprints).
    edit(&mut s, INITIALIZE_BASELINE, json!({"board":board})).unwrap();
    assert!(s.project().unwrap().board.baseline.is_some());

    // Place an explicitly assigned via for one of the active registry nets and attach a track to it.
    let via_net = created_net_ids[0];
    let scope = s.project().unwrap().net_scope();
    let project_id = s.project().unwrap().id();
    let via_target = json!({"kind":"persistent","project":project_id,"scope":scope,"net":via_net});
    let via_at = Point { x_nm: -20_000_000, y_nm: -20_000_000 };
    edit(&mut s, crate::ADD_VIA, json!({"board":board,"at":via_at,"target":via_target})).unwrap();
    let via_id = view(&s).vias().last().unwrap().id;

    let track_end = Point { x_nm: -15_000_000, y_nm: -20_000_000 };
    edit(&mut s, crate::ADD_TRACKS, json!({"board":board,"layer":top,"width_nm":250_000,"points":[via_at, track_end]})).unwrap();
    let track_id = view(&s).tracks().last().unwrap().id;

    // Add a rule scoped to the via's persistent net in both live and full modes so mode changes are exercised.
    create(
        &mut s,
        json!({"name":"Via Net Live","kind":"clearance_nm","scope":{"nets":[via_net]},"value_nm":310_000,"priority":1,"enabled":{"live":true,"full":false}}),
    );
    create(
        &mut s,
        json!({"name":"Via Net Full","kind":"clearance_nm","scope":{"nets":[via_net]},"value_nm":420_000,"priority":1,"enabled":{"live":false,"full":true}}),
    );

    // 1. Cold cooperative prep with a small 16-unit budget: instrument actual graph steps and
    //    terminal visits on every single step.
    let mut cold_project = s.snapshot().unwrap().as_ref().clone();
    cold_project.authored_copper = Default::default();
    let snap = Arc::new(cold_project);
    let mut warm_session = Session::default();
    warm_session.open_snapshot(Arc::clone(&snap));

    SYNC_GRAPH_BUILDS.with(|c| c.set(0));
    GRAPH_BUILDER_STEPS.with(|c| c.set(0));
    TERMINAL_NET_INDEX_BUILDS.with(|c| c.set(0));
    COOPERATIVE_TERMINAL_VISITS.with(|c| c.set(0));

    let mut prep = AuthoredCopperPrep::new(Arc::clone(&snap), target);
    let mut steps = 0usize;
    loop {
        let g_before = GRAPH_BUILDER_STEPS.with(|c| c.get());
        let t_before = COOPERATIVE_TERMINAL_VISITS.with(|c| c.get());
        let done = prep.step(16);
        let g_delta = GRAPH_BUILDER_STEPS.with(|c| c.get()) - g_before;
        let t_delta = COOPERATIVE_TERMINAL_VISITS.with(|c| c.get()) - t_before;

        assert_eq!(SYNC_GRAPH_BUILDS.with(|c| c.get()), 0, "AuthoredCopperPrep must never call synchronous Graph::build (step {steps})");
        assert_eq!(
            TERMINAL_NET_INDEX_BUILDS.with(|c| c.get()),
            0,
            "AuthoredCopperPrep must never call synchronous terminal_net_index (step {steps})"
        );
        assert!(prep.last_step_units() <= 16, "step {steps} exceeded 16-unit poll budget: {}", prep.last_step_units());
        assert!(g_delta <= 16, "step {steps} exceeded 16 graph builder steps: {g_delta}");
        assert!(t_delta <= 16, "step {steps} exceeded 16 cooperative terminal visits: {t_delta}");
        steps += 1;
        if done {
            break;
        }
        assert!(steps < 50_000, "registry prep did not converge");
    }
    let total_graph_steps = GRAPH_BUILDER_STEPS.with(|c| c.get());
    let total_terminal_visits = COOPERATIVE_TERMINAL_VISITS.with(|c| c.get());
    assert!(total_graph_steps > 24, "expected cooperative GraphBuilder to run across the populated registry, got {total_graph_steps}");
    assert!(total_terminal_visits > 0, "expected cooperative baseline terminal visits, got {total_terminal_visits}");

    // 2. Warm queries on the assigned via and attached track, including a Live <-> Full mode change,
    //    must perform ZERO graph steps, ZERO sync graph builds, and ZERO terminal index builds/visits.
    let via_live = warm_session.execute(EXPLAIN, &json!({"board":board,"object":via_id,"mode":"live","kind":"clearance_nm"})).unwrap();
    let track_live = warm_session.execute(EXPLAIN, &json!({"board":board,"object":track_id,"mode":"live","kind":"clearance_nm"})).unwrap();
    let track_full = warm_session.execute(EXPLAIN, &json!({"board":board,"object":track_id,"mode":"full","kind":"clearance_nm"})).unwrap();
    let via_full = warm_session.execute(EXPLAIN, &json!({"board":board,"object":via_id,"mode":"full","kind":"clearance_nm"})).unwrap();

    assert_eq!(via_live["target"]["net_state"], "persistent");
    assert_eq!(via_live["target"]["net"], json!(via_net));
    assert_eq!(track_live["target"]["net_state"], "persistent");
    assert_eq!(track_live["target"]["net"], json!(via_net));
    assert_eq!(kind_row(&track_live, "clearance_nm")["effective_value_nm"], 310_000);
    assert_eq!(kind_row(&track_full, "clearance_nm")["effective_value_nm"], 420_000);
    assert_eq!(kind_row(&via_full, "clearance_nm")["effective_value_nm"], 420_000);

    assert_eq!(SYNC_GRAPH_BUILDS.with(|c| c.get()), 0, "warm queries must trigger zero sync Graph::build calls");
    assert_eq!(TERMINAL_NET_INDEX_BUILDS.with(|c| c.get()), 0, "warm queries must trigger zero sync terminal_net_index builds");
    assert_eq!(GRAPH_BUILDER_STEPS.with(|c| c.get()), total_graph_steps, "warm queries + mode changes must trigger zero extra graph steps");
    assert_eq!(
        COOPERATIVE_TERMINAL_VISITS.with(|c| c.get()),
        total_terminal_visits,
        "warm queries + mode changes must trigger zero extra terminal visits"
    );

    // 3. Fallback pad (legacy center-only marker): uses AuthorityOnly cooperative prep without an
    //    island pass, and subsequent Live/Full mode switches do zero graph or terminal work.
    let mut legacy_project = s.snapshot().unwrap().as_ref().clone();
    legacy_project.authored_copper = Default::default();
    let legacy_snap = Arc::new(legacy_project);
    let mut legacy_session = Session::default();
    legacy_session.open_snapshot(Arc::clone(&legacy_snap));
    assert_eq!(legacy_snap.explain_prep_needed(board, &legacy_pad_addr), Some(ExplainPrepKind::AuthorityOnly));

    SYNC_GRAPH_BUILDS.with(|c| c.set(0));
    GRAPH_BUILDER_STEPS.with(|c| c.set(0));
    TERMINAL_NET_INDEX_BUILDS.with(|c| c.set(0));
    COOPERATIVE_TERMINAL_VISITS.with(|c| c.set(0));

    let mut auth_prep = AuthoredCopperPrep::new_authority_only(Arc::clone(&legacy_snap), target);
    let mut auth_steps = 0usize;
    loop {
        let g_before = GRAPH_BUILDER_STEPS.with(|c| c.get());
        let t_before = COOPERATIVE_TERMINAL_VISITS.with(|c| c.get());
        let done = auth_prep.step(16);
        assert_eq!(SYNC_GRAPH_BUILDS.with(|c| c.get()), 0);
        assert_eq!(TERMINAL_NET_INDEX_BUILDS.with(|c| c.get()), 0);
        assert!(GRAPH_BUILDER_STEPS.with(|c| c.get()) - g_before <= 16);
        assert!(COOPERATIVE_TERMINAL_VISITS.with(|c| c.get()) - t_before <= 16);
        auth_steps += 1;
        if done {
            break;
        }
        assert!(auth_steps < 50_000, "authority-only prep did not converge");
    }
    assert!(legacy_snap.has_cached_board_net_authority(), "authority cache must be populated");
    assert!(!legacy_snap.has_cached_authored_copper(), "authority-only prep must NOT run an island pass");
    assert_eq!(legacy_snap.explain_prep_needed(board, &legacy_pad_addr), None);

    let g_warm = GRAPH_BUILDER_STEPS.with(|c| c.get());
    let t_warm = COOPERATIVE_TERMINAL_VISITS.with(|c| c.get());
    for mode in ["live", "full"] {
        let reply = legacy_session.execute(EXPLAIN, &json!({"board":board,"object":legacy_pad_addr,"mode":mode})).unwrap();
        assert_eq!(reply["target"]["object"], legacy_pad_addr);
        assert_eq!(reply["target"]["net_state"], "persistent");
        assert_eq!(reply["target"]["net"], json!(legacy_net));
    }
    assert_eq!(SYNC_GRAPH_BUILDS.with(|c| c.get()), 0);
    assert_eq!(TERMINAL_NET_INDEX_BUILDS.with(|c| c.get()), 0);
    assert_eq!(GRAPH_BUILDER_STEPS.with(|c| c.get()), g_warm);
    assert_eq!(COOPERATIVE_TERMINAL_VISITS.with(|c| c.get()), t_warm);
}

/// `rules.explain` shares current-based minimum track width sizing (`width_sizing_for` / `derived` /
/// derived `floor`) with `rules.inspect`: floor-only resolution, floor tightening an authored minimum,
/// authored minimum exceeding the floor, cross-kind conflict with `preferred_track_width_nm`, and
/// inconclusive sizing (`layer_required`, `unknown_thickness`, `incomplete_intent`, `conflicting_classes`).
#[test]
fn explain_matches_inspect_for_current_based_minimum_width_sizing() {
    let mut s = routed_fixture();
    let board = board_id(&s);
    let project_id = s.project().unwrap().id();
    let layers = copper_layers(&s);
    let top = layers[0];
    let pad_address = {
        let v = view(&s);
        let fp = v.footprints().find(|fp| !fp.component.is_empty()).unwrap();
        let pad = fp.pads.iter().find(|p| p.net.is_some()).unwrap();
        format!("{}:{}", fp.id, pad.number)
    };
    let power = class(&mut s, "Power");
    let other = class(&mut s, "Other");
    let net = assign_pad_to_classes(&mut s, &pad_address, &[power, other]);
    let scope = s.project().unwrap().net_scope();
    let net_target = json!({"kind":"net","address":{"project":project_id,"scope":scope,"net":net}});
    let class_target = |c: Uuid| json!({"kind":"net_class","project":project_id,"class":c});
    let set_intent = |s: &mut Session, target: Value, intent: Value| {
        edit(s, crate::nets::intent::SET, json!({"version":1,"target":target,"intent":intent})).unwrap();
    };
    let assert_parity = |s: &mut Session, layer: Option<Uuid>, kind: &str| -> Value {
        let mut ex_params = json!({"board":board,"net":net,"kind":kind,"mode":"full"});
        let mut in_resolve = json!({"board":board,"net":net,"kind":kind,"mode":"full"});
        if let Some(layer_id) = layer {
            ex_params["layer"] = json!(layer_id);
            in_resolve["layer"] = json!(layer_id);
        }
        let ex = explain(s, ex_params);
        let ins = s.execute(INSPECT, &json!({"resolve": in_resolve})).unwrap();
        let row = kind_row(&ex, kind).clone();
        assert_eq!(row["level"], ins["level"], "level parity for {kind}");
        assert_eq!(row["conflicts"], ins["conflicts"], "conflicts parity for {kind}");
        if kind == "min_track_width_nm" {
            assert_eq!(row["effective_value_nm"], ins["value_nm"], "value_nm parity for {kind}");
            assert_eq!(row.get("derived").cloned().unwrap_or(Value::Null), ins["derived"], "derived parity for {kind}");
        } else {
            let ins_eff = ins["winner"].as_object().and_then(|w| w.get("value_nm")).cloned().unwrap_or(Value::Null);
            assert_eq!(row["effective_value_nm"], ins_eff, "effective_value_nm parity for {kind}");
            assert!(row.get("derived").is_none());
        }
        row
    };

    // 1. Set 3 A / 10 K on class Power; without a layer, sizing is inconclusive (`layer_required`).
    let intent_3a = json!({"maximum_continuous_current":{"value":"3","unit":"A"},"allowed_temperature_rise":{"value":"10","unit":"K"}});
    set_intent(&mut s, class_target(power), intent_3a.clone());
    let no_layer = assert_parity(&mut s, None, "min_track_width_nm");
    assert_eq!(no_layer["status"], "unresolved");
    assert_eq!(no_layer["effective_value_nm"], Value::Null);
    assert_eq!(no_layer["derived"]["status"], "layer_required");

    // 2. With a layer but no copper thickness configured on the stackup -> `unknown_thickness`.
    let mut setup = serde_json::to_value(s.project().unwrap().board_setup().unwrap()).unwrap();
    setup["stackup"]["layer_groups"] = json!([]);
    for stratum in setup["stackup"]["strata"].as_array_mut().unwrap() {
        if stratum.get("layer") == Some(&json!(top)) {
            stratum.as_object_mut().unwrap().remove("thickness_nm");
            stratum.as_object_mut().unwrap().remove("thickness_basis");
            stratum.as_object_mut().unwrap().remove("base_copper");
        }
    }
    edit(&mut s, crate::SET_BOARD_SETUP, json!({"board":board,"setup":setup})).unwrap();
    let unknown = assert_parity(&mut s, Some(top), "min_track_width_nm");
    assert_eq!(unknown["status"], "unresolved");
    assert_eq!(unknown["effective_value_nm"], Value::Null);
    assert_eq!(unknown["derived"]["status"], "unknown_thickness");

    // 3. Configure 35 µm stated base foil -> derived floor ~1.367 mm resolves with no authored rule.
    for stratum in setup["stackup"]["strata"].as_array_mut().unwrap() {
        if stratum.get("layer") == Some(&json!(top)) {
            stratum["base_copper"] = json!({"thickness_nm":35_000});
        }
    }
    edit(&mut s, crate::SET_BOARD_SETUP, json!({"board":board,"setup":setup})).unwrap();
    let floor_only = assert_parity(&mut s, Some(top), "min_track_width_nm");
    let floor_nm = floor_only["effective_value_nm"].as_i64().unwrap();
    assert_eq!(floor_only["status"], "resolved");
    assert_eq!(floor_only["derived"]["status"], "unverified");
    assert_eq!(floor_only["derived"]["value_nm"], floor_nm);
    assert!(floor_only["active_rules"].as_array().unwrap().is_empty());

    // 4. Add an all-layer preference below the derived floor (1.200 mm):
    //    - Without a query layer (and with no authored layer-scoped rules), `preferred_track_width_nm`
    //      still exposes `related_derived` with `status == "layer_required"` and the class owner.
    //    - With a query layer, min stays resolved with conflict + `related_rules` naming the preference;
    //      filtered `preferred_track_width_nm` becomes conflict with null value AND exposes
    //      `related_derived` carrying the binding floor, source, and reason.
    let pref_id = create(&mut s, definition("Preferred", "preferred_track_width_nm", json!({"net_classes":[power]}), 1_200_000));
    let pref_no_layer = assert_parity(&mut s, None, "preferred_track_width_nm");
    assert_eq!(pref_no_layer["status"], "resolved");
    assert_eq!(pref_no_layer["effective_value_nm"], 1_200_000);
    assert_eq!(pref_no_layer["related_derived"]["kind"], "min_track_width_nm");
    assert_eq!(pref_no_layer["related_derived"]["binding"], false);
    assert_eq!(pref_no_layer["related_derived"]["derived"]["status"], "layer_required");
    assert_eq!(pref_no_layer["related_derived"]["derived"]["source"]["net_classes"], json!([power]));
    assert!(pref_no_layer["related_derived"]["reason"].as_str().unwrap().contains("layer_required"), "{pref_no_layer:#}");

    let min_with_pref = assert_parity(&mut s, Some(top), "min_track_width_nm");
    assert_eq!(min_with_pref["status"], "resolved");
    assert_eq!(min_with_pref["effective_value_nm"], floor_nm);
    assert_eq!(min_with_pref["conflicts"][0]["properties"], json!(["preferred_track_width_nm", "min_track_width_nm"]));
    assert_eq!(min_with_pref["related_rules"][0]["id"], pref_id.to_string());

    let pref_conflict = assert_parity(&mut s, Some(top), "preferred_track_width_nm");
    assert_eq!(pref_conflict["status"], "conflict");
    assert_eq!(pref_conflict["effective_value_nm"], Value::Null);
    assert_eq!(pref_conflict["conflicts"][0]["properties"], json!(["preferred_track_width_nm", "min_track_width_nm"]));
    assert_eq!(pref_conflict["related_derived"]["kind"], "min_track_width_nm");
    assert_eq!(pref_conflict["related_derived"]["binding"], true);
    assert_eq!(pref_conflict["related_derived"]["derived"]["value_nm"], floor_nm);
    assert_eq!(pref_conflict["related_derived"]["derived"]["source"]["net_classes"], json!([power]));
    assert!(pref_conflict["related_derived"]["reason"].as_str().unwrap().contains(&floor_nm.to_string()), "{pref_conflict:#}");

    // 5. Add an authored minimum below the derived floor (300 µm) -> floor still wins, authored entry is
    //    less_restrictive with reason naming current-based width sizing, active_rules remains empty.
    //    Filtered `preferred_track_width_nm` keeps the weaker authored rule in `related_rules` AND
    //    reports the binding derived floor in `related_derived`.
    let low_min = create(&mut s, definition("Low Min", "min_track_width_nm", json!({"nets":[net]}), 300_000));
    let floor_beats_rule = assert_parity(&mut s, Some(top), "min_track_width_nm");
    assert_eq!(floor_beats_rule["status"], "resolved");
    assert_eq!(floor_beats_rule["effective_value_nm"], floor_nm);
    assert!(floor_beats_rule["active_rules"].as_array().unwrap().is_empty());
    let low_entry = floor_beats_rule["entries"].as_array().unwrap().iter().find(|e| e["id"] == low_min.to_string()).unwrap();
    assert_eq!(low_entry["status"], "less_restrictive");
    assert!(low_entry["reason"].as_str().unwrap().contains("current-based width sizing"), "{low_entry:#}");

    let pref_with_low_min = assert_parity(&mut s, Some(top), "preferred_track_width_nm");
    assert_eq!(pref_with_low_min["status"], "conflict");
    assert_eq!(pref_with_low_min["related_rules"][0]["id"], low_min.to_string());
    assert_eq!(pref_with_low_min["related_rules"][0]["value_nm"], 300_000);
    let floor = &pref_with_low_min["conflicts"][0]["derived_floor"];
    assert_eq!(floor["value_nm"], floor_nm);
    assert_eq!(floor["source"]["net_classes"], json!([power]));
    assert_eq!(floor["layer"], json!(top));
    assert_eq!(pref_with_low_min["related_derived"]["binding"], true);
    assert_eq!(pref_with_low_min["related_derived"]["derived"]["value_nm"], floor_nm);
    assert!(pref_with_low_min["related_derived"]["reason"].as_str().unwrap().contains("300000 nm"), "{pref_with_low_min:#}");

    // 6. Add a stricter authored minimum above the derived floor (1.500 mm) -> authored rule wins and is active.
    let high_min = create(&mut s, definition("High Min", "min_track_width_nm", json!({"nets":[net]}), 1_500_000));
    let rule_beats_floor = assert_parity(&mut s, Some(top), "min_track_width_nm");
    assert_eq!(rule_beats_floor["status"], "resolved");
    assert_eq!(rule_beats_floor["effective_value_nm"], 1_500_000);
    assert_eq!(rule_beats_floor["active_rules"].as_array().unwrap().len(), 1);
    assert_eq!(rule_beats_floor["active_rules"][0]["id"], high_min.to_string());
    assert!(rule_beats_floor["conflicts"][0].get("derived_floor").is_none());

    // 7. Conflicting class intent makes sizing inconclusive even with authored winners -> status unresolved,
    //    high_min entry unresolved, low_min entry less_restrictive, effective_value_nm null.
    let partial = json!({"maximum_continuous_current":{"value":"2","unit":"A"}});
    set_intent(&mut s, class_target(other), partial.clone());
    let conflicting = assert_parity(&mut s, Some(top), "min_track_width_nm");
    assert_eq!(conflicting["status"], "unresolved");
    assert_eq!(conflicting["effective_value_nm"], Value::Null);
    assert_eq!(conflicting["derived"]["status"], "conflicting_classes");
    assert!(conflicting["active_rules"].as_array().unwrap().is_empty());
    let high_entry = conflicting["entries"].as_array().unwrap().iter().find(|e| e["id"] == high_min.to_string()).unwrap();
    let low_entry = conflicting["entries"].as_array().unwrap().iter().find(|e| e["id"] == low_min.to_string()).unwrap();
    assert_eq!(high_entry["status"], "unresolved");
    assert_eq!(low_entry["status"], "less_restrictive");

    // 8. Incomplete net intent overrides classes and also reports unresolved / incomplete_intent;
    //    completing net intent resolves again.
    set_intent(&mut s, net_target.clone(), partial);
    let incomplete = assert_parity(&mut s, Some(top), "min_track_width_nm");
    assert_eq!(incomplete["status"], "unresolved");
    assert_eq!(incomplete["derived"]["status"], "incomplete_intent");

    set_intent(&mut s, net_target, intent_3a);
    let resolved = assert_parity(&mut s, Some(top), "min_track_width_nm");
    assert_eq!(resolved["status"], "resolved");
    assert_eq!(resolved["effective_value_nm"], 1_500_000);
    assert_eq!(resolved["derived"]["source"]["net"], json!(net));

    // 9. Equal-rank conflicting preferences (MustAgree conflict, no resolved preferred width)
    //    must not claim the derived minimum is "satisfied by this preference".
    let _pref_tie = create(&mut s, definition("Preferred B", "preferred_track_width_nm", json!({"net_classes":[power]}), 2_000_000));
    let pref_tie_conflict = assert_parity(&mut s, Some(top), "preferred_track_width_nm");
    assert_eq!(pref_tie_conflict["status"], "conflict");
    assert_eq!(pref_tie_conflict["effective_value_nm"], Value::Null);
    assert_eq!(pref_tie_conflict["related_derived"]["kind"], "min_track_width_nm");
    assert_eq!(pref_tie_conflict["related_derived"]["binding"], false);
    assert_eq!(pref_tie_conflict["related_derived"]["derived"]["value_nm"], floor_nm);
    let tie_reason = pref_tie_conflict["related_derived"]["reason"].as_str().unwrap();
    assert!(tie_reason.contains("no single preferred width resolved"), "{pref_tie_conflict:#}");
    assert!(!tie_reason.contains("satisfied by this preference"), "{pref_tie_conflict:#}");
}

/// F2 regression: `BoardView::pad_probe_faces_for` retains pad-owned copper artwork for the
/// requested pad even when another pad on the same footprint also carries pad-owned copper
/// artwork (and never triggers `terminal_net_index` builds).
#[test]
fn pad_probe_faces_for_matches_full_footprint_with_multi_pad_copper_artwork() {
    use crate::{
        board::{
            definition::{PadShape, RectPad, USER_ARTWORK_FORMAT},
            padstack::{LandGeometry, LayerFeature, OffsetLand, PadStack},
            update::{INITIALIZE_BASELINE, TERMINAL_NET_INDEX_BUILDS},
            user_artwork::{Artwork, CopperOwner, LayerRef, LocalSide},
        },
        library_graphics::{Fill, Geometry, Graphic},
    };
    use std::sync::Arc;

    let mut s = routed_fixture();
    edit(&mut s, INITIALIZE_BASELINE, json!({})).unwrap();
    let target = view(&s).target;
    let fp_id = format!("footprint-{}", s.project().unwrap().board.footprints()[0].id);

    let mut project = (*s.snapshot().unwrap()).clone();
    {
        let physical = Arc::make_mut(&mut project.board);
        let key = physical.footprints()[0].key().unwrap();
        let def = Arc::make_mut(physical.definitions.get_mut(&key).unwrap());
        def.format = USER_ARTWORK_FORMAT.into();
        let pad1 = def.pads.iter().find(|p| p.number == "1").unwrap().clone();
        let pad2 = def.pads.iter().find(|p| p.number == "2").unwrap().clone();
        let overlay_for = |pad: &RectPad| {
            let hw = pad.width_nm / 2;
            let hh = pad.height_nm / 2;
            Artwork::Shape {
                layer: LayerRef::Copper { side: LocalSide::Mounting, owner: CopperOwner::Pad { number: pad.number.clone() } },
                shape: Graphic {
                    geometry: Geometry::Rectangle {
                        min: Point { x_nm: pad.center.x_nm - hw, y_nm: pad.center.y_nm - hh },
                        max: Point { x_nm: pad.center.x_nm + hw + 300_000, y_nm: pad.center.y_nm + hh },
                    },
                    stroke_nm: 0,
                    fill: Fill::Solid,
                },
            }
        };
        def.layer_artwork.push(overlay_for(&pad1));
        def.layer_artwork.push(overlay_for(&pad2));
        // Shift pad 1's mounting solder-mask opening onto the artwork extension only, so it
        // reads as open iff `attach_pad_copper` succeeded for pad 1 despite pad 2's artwork.
        let p1 = def.pads.iter_mut().find(|p| p.number == "1").unwrap();
        p1.pad_stack = Some(Box::new(PadStack {
            mounting_mask: Some(LayerFeature::Shape {
                land: OffsetLand {
                    geometry: LandGeometry { width_nm: 100_000, height_nm: 100_000, rotation: 0, shape: PadShape::Rectangle, corner_radius_nm: 0 },
                    offset: Point { x_nm: p1.width_nm / 2 + 150_000, y_nm: 0 },
                },
            }),
            ..PadStack::default()
        }));
    }

    let snap = Arc::new(project);
    let board = snap.board_view(target).unwrap();
    let full = board.footprint(&fp_id).unwrap();
    assert!(full.pad_copper_error.is_none(), "expected valid pad copper artwork on both pads: {:?}", full.pad_copper_error);
    assert!(board.pad_probe_faces(&full, "1").open[0], "artwork extension must expose pad 1 under the shifted mask opening");

    TERMINAL_NET_INDEX_BUILDS.with(|c| c.set(0));
    for pad_no in ["1", "2"] {
        assert_eq!(board.pad_probe_faces_for(&fp_id, pad_no), Some(board.pad_probe_faces(&full, pad_no)), "pad {pad_no}");
    }
    assert_eq!(TERMINAL_NET_INDEX_BUILDS.with(|c| c.get()), 0, "pad_probe_faces_for must never build terminal_net_index");
}

/// A worker on an obsolete project clone must not replace the newer snapshot's prepared data,
/// even if its last slice runs after publication on a different view or the live MCP queue.
#[test]
fn late_copper_preparation_cannot_evict_a_newer_snapshot() {
    use crate::board::track::AuthoredCopperPrep;

    let mut session = routed_fixture();
    let old = session.snapshot().unwrap();
    let target = old.board_target().unwrap();
    let mut late = AuthoredCopperPrep::new(Arc::clone(&old), target);
    assert!(!late.step(1));
    edit(&mut session, crate::ADD_VIA, json!({"board":target.board, "at":{"x_nm":5_000_000,"y_nm":25_000_000}})).unwrap();
    let new = session.snapshot().unwrap();
    let mut current = AuthoredCopperPrep::new(Arc::clone(&new), target);
    assert!(current.step(200_000));
    assert!(new.has_cached_authored_copper());
    assert!(late.step(200_000));
    assert!(old.has_cached_authored_copper());
    assert!(new.has_cached_authored_copper() && new.has_cached_board_net_authority());
}

/// F3 regression: on a cold snapshot, both preparation kinds build the graph without a synchronous
/// `build_named_graph` or `Graph::build`, and charge each unassigned via before a late assignment
/// and each placement scanned because an unplaced definition declares a net tie.
#[test]
fn cooperative_prep_charges_cold_graph_late_via_assignment_and_unused_tie_scans() {
    use crate::{
        ADD_VIA, SET_VIA_NET,
        board::{pad_groups::Group, track::AuthoredCopperPrep, work::EXPLAIN_SCAN_VISITS},
        net_labels::NAMED_GRAPH_BUILDS,
        nets::SYNC_GRAPH_BUILDS,
        persistence::{decode_documents, encode_documents},
    };

    let cold_copy = |session: &Session| {
        let docs = encode_documents(session.snapshot().unwrap()).unwrap();
        let mut project = (*decode_documents(&docs).unwrap()).clone();
        project.named_graph = Arc::default();
        project.authored_copper = Default::default();
        project
    };
    // Prepare in steps of 8 units and return the total.
    let prepare = |project: Project, authority_only: bool| {
        let cold = Arc::new(project);
        assert!(!cold.has_cached_named_graph());
        let target = cold.board_target().unwrap();
        let mut prep = if authority_only {
            AuthoredCopperPrep::new_authority_only(Arc::clone(&cold), target)
        } else {
            AuthoredCopperPrep::new(Arc::clone(&cold), target)
        };
        NAMED_GRAPH_BUILDS.with(|count| count.set(0));
        SYNC_GRAPH_BUILDS.with(|count| count.set(0));
        let mut visits = 0;
        loop {
            EXPLAIN_SCAN_VISITS.with(|count| count.set(0));
            let done = prep.step(8);
            let scanned = EXPLAIN_SCAN_VISITS.with(|count| count.get());
            assert!(scanned <= 8, "one slice inspected {scanned} vias, definitions or placements");
            visits += scanned;
            assert!(prep.last_step_units() <= 8, "a step must not exceed its budget");
            assert!(prep.total_units() < 200_000, "cooperative preparation did not terminate");
            if done {
                break;
            }
        }
        let mut expected = cold.board.vias.len();
        if !authority_only {
            expected += cold.board.definitions.len();
            if cold.board.definitions.values().any(|definition| !definition.net_ties.is_empty()) {
                expected += cold.board.footprints().len();
            }
        }
        assert_eq!(visits, expected);
        assert_eq!(NAMED_GRAPH_BUILDS.with(|count| count.get()), 0, "no synchronous build_named_graph");
        assert_eq!(SYNC_GRAPH_BUILDS.with(|count| count.get()), 0, "no synchronous Graph::build");
        assert!(cold.has_cached_named_graph() && cold.has_cached_board_net_authority());
        assert!(cold.borrowed_electrical_connectivity().has_overview_index());
        assert_eq!(cold.has_cached_authored_copper(), !authority_only);
        prep.total_units()
    };

    let mut session = routed_fixture();
    let without_vias = prepare(cold_copy(&session), true);
    let board = board_id(&session);
    for i in 0..32 {
        edit(&mut session, ADD_VIA, json!({"board": board, "at": {"x_nm": 5_000_000 + i * 1_000_000, "y_nm": 25_000_000}})).unwrap();
    }
    let unassigned = prepare(cold_copy(&session), true);
    assert!(unassigned >= without_vias + 32, "32 unassigned vias added only {} units", unassigned - without_vias);

    // Only the last via in board order is assigned, so the intent check passes 31 others first.
    let last = session.project().unwrap().board.vias.last().unwrap().id;
    let registry = session.project().unwrap().inspect_net_registry().unwrap();
    let target = json!({"kind": "derived", "anchor": registry["nets"][0]["anchor"]});
    edit(&mut session, SET_VIA_NET, json!({"vias": [last], "target": target})).unwrap();
    let vias = &session.project().unwrap().board.vias;
    assert_eq!(vias.iter().position(|via| via.net_assignment.is_some()), Some(31));
    prepare(cold_copy(&session), true);

    let plain = cold_copy(&session);
    let placements = plain.board.footprints().len();
    assert!(placements > 0 && plain.board.definitions.values().all(|definition| definition.net_ties.is_empty()));
    // Declare a net tie on a definition that no placement uses, last in scan order.
    let mut tied = plain.clone();
    let physical = Arc::make_mut(&mut tied.board);
    let mut unused = (**physical.definitions.values().next().unwrap()).clone();
    unused.net_ties = vec![Group { id: "bridge".into(), pads: vec!["1".into(), "2".into()] }];
    let mut key = physical.definitions.keys().next_back().unwrap().clone();
    key.0.push('~');
    assert!(physical.definitions.insert(key, Arc::new(unused)).is_none());
    let (plain, tied) = (prepare(plain, false), prepare(tied, false));
    assert!(tied > plain + placements, "scanning {placements} placements for an unused tie added only {} units", tied - plain);
}
