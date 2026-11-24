//! Top/bottom pairs of drawing layers: two layers that share a role and name each other.

use super::*;

/// The board header written for a setup with declared layer roles, and so with pairs.
const ROLE_BOARD: &str = "pcbcraft-board/54";
/// The setup-profile header written for a setup with declared layer roles.
const ROLE_PROFILE: &str = "pcbcraft-setup-profile/6";

/// Part roles declared as top/bottom pairs, each with one front and one back layer.
const PAIRED: [&str; 5] = ["assembly", "courtyard", "body_3d", "glue", "vendor_paste_relief"];
/// Roles declared on one unsided layer each, including the three board roles, which are never paired.
const SINGLE: [&str; 10] = [
    "fabrication_notes",
    "dimensions",
    "keep_out",
    "glue",
    "assembly_notes",
    "vendor_panel_rail",
    "vendor_test_fixture",
    "vendor_label_area",
    "vendor_heatsink",
    "vendor_x_ray",
    "vendor_coating_mask",
];

/// A mechanical layer record as a GUI or MCP caller submits it.
fn mechanical(name: &str, role: &str, side: Option<&str>) -> Value {
    let mut layer = json!({"id":crate::fresh_id().unwrap(), "name":name, "purpose":"mechanical", "role":role});
    if let Some(side) = side {
        layer["side"] = json!(side);
    }
    layer
}

/// Add 20 mechanical layers to `setup`: 5 pairs on 10 layers and 10 single roles, 15 roles in all
/// (8 this build knows and 7 it does not). Returns each pair as (role, front id, back id).
fn add_pairs_and_roles(setup: &mut Value) -> Vec<(String, String, String)> {
    let layers = setup["layers"].as_array_mut().unwrap();
    let mut pairs = Vec::new();
    for role in PAIRED {
        let mut front = mechanical(&format!("Mechanical {role} A"), role, Some("front"));
        let mut back = mechanical(&format!("Mechanical {role} B"), role, Some("back"));
        front["partner"] = back["id"].clone();
        back["partner"] = front["id"].clone();
        pairs.push((role.to_string(), text(&front["id"]), text(&back["id"])));
        layers.push(front);
        layers.push(back);
    }
    for role in SINGLE {
        layers.push(mechanical(&format!("Mechanical {role}"), role, None));
    }
    pairs.sort();
    pairs
}

/// A JSON string as an owned string.
fn text(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

/// The pairs project inspection reports, as (role, front, back).
fn inspected_pairs(s: &Session) -> Vec<(String, String, String)> {
    let inspection = s.inspect();
    let mut pairs: Vec<_> = inspection["project"]["board"]["layer_pairs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| (text(&pair["role"]), text(&pair["front"]), text(&pair["back"])))
        .collect();
    pairs.sort();
    pairs
}

/// A synthetic board with 15 roles (8 known, 7 unknown) and 5 top/bottom pairs, built through
/// the shared setup command, loads and saves with every role and pair unchanged: in the board
/// file, in the packed project and in a setup profile. Undo returns the board to its earlier
/// format and bytes, and an earlier board header cannot carry the pairs.
#[test]
fn fifteen_roles_and_five_pairs_round_trip_unchanged() {
    let mut s = session(2);
    let plain = saved_board(&s, "pcbcraft-board/2");
    let mut candidate = setup(&s);
    let pairs = add_pairs_and_roles(&mut candidate);
    apply(&mut s, SET_BOARD_SETUP, json!({"setup":candidate}));

    // Inspection lists every pair once, front first, and every role.
    assert_eq!(pairs.len(), 5);
    assert_eq!(inspected_pairs(&s), pairs);
    let board = s.inspect()["project"]["board"].clone();
    let mut roles: Vec<_> = board["setup"]["layers"].as_array().unwrap().iter().filter_map(|layer| layer["role"].as_str()).collect();
    assert_eq!(roles.len(), 20);
    roles.sort_unstable();
    roles.dedup();
    assert_eq!(roles.len(), 15);
    assert_eq!(roles.iter().filter(|role| LayerRole::parse(role).unwrap().is_known()).count(), 8);
    let mut unknown: Vec<_> = PAIRED.iter().chain(&SINGLE).filter(|role| role.starts_with("vendor_")).map(|role| role.to_string()).collect();
    unknown.sort();
    assert_eq!(board["unknown_layer_roles"], json!(unknown));

    // The board file keeps every role and pair, byte for byte.
    let setup_before = s.snapshot().unwrap().board_setup().cloned().unwrap();
    let documents = saved_board(&s, ROLE_BOARD);
    let reopened = persistence::decode_documents(&documents).unwrap();
    assert_eq!(reopened.board_setup(), Some(&setup_before));
    assert_eq!(reopened.board_setup().unwrap().layer_pairs(), setup_before.layer_pairs());
    let mut opened = Session::default();
    opened.open_snapshot(reopened);
    assert_eq!(inspected_pairs(&opened), pairs);

    // So does the packed project.
    let packed = persistence::encode_packed(s.snapshot().unwrap()).unwrap();
    let unpacked = persistence::decode_packed(&packed).unwrap();
    assert_eq!(unpacked.project.board_setup(), Some(&setup_before));
    assert_eq!(persistence::encode_documents(unpacked.project).unwrap(), documents);

    // And a setup profile, which also rebases the pairs onto another board's layers.
    let profile = profile::SetupProfile::new("Mechanical roles".into(), setup_before.clone(), crate::board::silkscreen::Settings::default()).unwrap();
    let bytes = profile.encode().unwrap();
    assert!(String::from_utf8(bytes.clone()).unwrap().contains(ROLE_PROFILE));
    let read = profile::SetupProfile::decode(&bytes).unwrap();
    assert_eq!(read.encode().unwrap(), bytes);
    assert_eq!(read.setup.layer_pairs(), setup_before.layer_pairs());
    let target = session(2);
    let rebased = target.snapshot().unwrap().board_setup().unwrap().with_profile(&read).unwrap();
    assert_eq!(rebased.layer_pairs().len(), 5);
    for pair in rebased.layer_pairs() {
        assert_eq!(rebased.layer_partner(pair.front), Some(pair.back));
        assert_eq!(rebased.layer_partner(pair.back), Some(pair.front));
    }

    // An earlier header cannot carry roles or pairs; undo restores the earlier format and bytes.
    refused_because(&with_header(&documents, ROLE_BOARD, "pcbcraft-board/41"), "drawing-layer roles require board format");
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(saved_board(&s, "pcbcraft-board/2"), plain);
}

/// Each malformed pair is refused before any change, naming what is wrong.
#[test]
fn malformed_pairs_are_refused_without_change() {
    let mut s = session(2);
    let revision = s.revision();
    let mut base = setup(&s);
    add_pairs_and_roles(&mut base);
    let partner_of = |setup: &mut Value, name: &str, partner: Value| layer(setup, name)["partner"] = partner;
    let id_of = |setup: &mut Value, name: &str| layer(setup, name)["id"].clone();

    let mut one_sided = base.clone();
    let other = id_of(&mut one_sided, "Mechanical dimensions");
    partner_of(&mut one_sided, "Mechanical assembly A", other);
    reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":one_sided,"expected_revision":revision}), "must name each other");

    let mut different_roles = base.clone();
    layer(&mut different_roles, "Mechanical assembly B")["role"] = json!("dimensions");
    reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":different_roles,"expected_revision":revision}), "must have the same role");

    let mut same_side = base.clone();
    layer(&mut same_side, "Mechanical assembly B")["side"] = json!("front");
    reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":same_side,"expected_revision":revision}), "must be on opposite sides");

    // Both members need a side; an unsided pair is never ordered by ID instead.
    let mut unsided = base.clone();
    layer(&mut unsided, "Mechanical assembly B").as_object_mut().unwrap().remove("side");
    reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":unsided,"expected_revision":revision}), "must each have a side");

    // Board roles document the whole board and are never paired, even front and back.
    for role in ["fabrication_notes", "dimensions", "assembly_notes"] {
        let mut board_role = base.clone();
        for name in ["Mechanical assembly A", "Mechanical assembly B"] {
            layer(&mut board_role, name)["role"] = json!(role);
        }
        reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":board_role,"expected_revision":revision}), "which is never paired");
    }

    let mut no_role = base.clone();
    let partner = id_of(&mut no_role, "Front fabrication");
    partner_of(&mut no_role, "Back fabrication", partner);
    reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":no_role,"expected_revision":revision}), "needs a role to be paired");

    let mut itself = base.clone();
    let own = id_of(&mut itself, "Mechanical dimensions");
    partner_of(&mut itself, "Mechanical dimensions", own);
    reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":itself,"expected_revision":revision}), "not in the setup or is itself");

    let mut missing = base.clone();
    partner_of(&mut missing, "Mechanical dimensions", json!(crate::fresh_id().unwrap()));
    reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":missing,"expected_revision":revision}), "not in the setup or is itself");

    // A second pair for a role that already has one.
    let mut second = base.clone();
    for (name, side) in [("Mechanical dimensions", "front"), ("Mechanical keep_out", "back")] {
        layer(&mut second, name)["role"] = json!("assembly");
        layer(&mut second, name)["side"] = json!(side);
    }
    let (a, b) = (id_of(&mut second, "Mechanical dimensions"), id_of(&mut second, "Mechanical keep_out"));
    partner_of(&mut second, "Mechanical dimensions", b);
    partner_of(&mut second, "Mechanical keep_out", a);
    reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":second,"expected_revision":revision}), "already has a top/bottom pair");

    // A pair on copper is refused by the role rule: copper layers take no role.
    let mut copper = setup(&s);
    let (top, bottom) = (id_of(&mut copper, "Top"), id_of(&mut copper, "Bottom"));
    for (name, partner) in [("Top", bottom), ("Bottom", top)] {
        layer(&mut copper, name)["role"] = json!("assembly");
        partner_of(&mut copper, name, partner);
    }
    reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":copper,"expected_revision":revision}), "cannot have a role");

    // The well-formed base is accepted.
    apply(&mut s, SET_BOARD_SETUP, json!({"setup":base}));
    assert_eq!(s.inspect()["project"]["board"]["layer_pairs"].as_array().unwrap().len(), 5);
}
