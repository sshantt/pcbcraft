//! Front/back layer pairs through the shared commands, board setup and the native codecs.
use super::*;
use crate::board::setup::profile::SetupProfile;
use crate::{ADD_LAYER_PAIR, INSPECT_LAYER_PAIRS, REMOVE_LAYER_PAIR};

/// A two-layer board whose catalog has a front and a back layer for every pair role: the preset
/// mask, paste, silkscreen, fabrication and courtyard layers, plus assembly, 3D body, adhesive
/// and mechanical layers added through the setup command.
fn paired_board() -> Session {
    let mut s = session(2);
    let mut candidate = s.project().unwrap().board_setup().unwrap().clone();
    for (purpose, name) in [
        (LayerPurpose::Assembly, "assembly"),
        (LayerPurpose::Body3d, "3D body"),
        (LayerPurpose::Adhesive, "adhesive"),
        (LayerPurpose::Mechanical, "mechanical"),
    ] {
        for (side, prefix) in [(Side::Front, "Front"), (Side::Back, "Back")] {
            candidate = candidate.with_added_technical_layer(format!("{prefix} {name}"), purpose, Some(side)).unwrap();
        }
    }
    apply(&mut s, SET_BOARD_SETUP, json!({"setup":candidate}));
    s
}

/// The ID of the layer called `name`, found by name only to arrange the test.
fn id(s: &Session, name: &str) -> Uuid {
    s.project().unwrap().board_setup().unwrap().layers().iter().find(|layer| layer.name == name).unwrap().id
}

/// The one front and one back layer of the catalog that suit `role`.
fn sides(s: &Session, role: PairRole) -> (Uuid, Uuid) {
    let layers = s.project().unwrap().board_setup().unwrap().layers();
    let one = |side| {
        let found: Vec<_> = layers.iter().filter(|layer| role.accepts(layer) && layer.side == Some(side)).collect();
        assert_eq!(found.len(), 1, "{role} {side:?}");
        found[0].id
    };
    (one(Side::Front), one(Side::Back))
}

/// The listed pairs as (role, top, bottom), read through the inspect command.
fn listed(s: &mut Session) -> Vec<(String, Uuid, Uuid)> {
    let reply = s.execute(INSPECT_LAYER_PAIRS, &json!({})).unwrap();
    assert_eq!(reply["revision"], s.revision());
    reply["layer_pairs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            let layer = |side: &str| serde_json::from_value(pair[side]["id"].clone()).unwrap();
            (pair["role"].as_str().unwrap().to_owned(), layer("top"), layer("bottom"))
        })
        .collect()
}

/// The same documents with only the board header changed.
fn with_board_format(documents: &persistence::Documents, format: &str) -> persistence::Documents {
    let path = persistence::test_board_path(documents);
    let mut board: Value = serde_json::from_slice(&documents[&path]).unwrap();
    board["format"] = json!(format);
    let mut changed = documents.clone();
    changed.insert(path, serde_json::to_vec_pretty(&board).unwrap());
    changed
}

/// Each pair kind is created as one undo step, listed, saved and reopened unchanged, and removed
/// as one undo step; removing every pair gives back the board's original bytes.
#[test]
fn every_pair_kind_is_created_listed_removed_and_round_tripped() {
    let mut s = paired_board();
    let original = saved_board(&s);
    assert!(listed(&mut s).is_empty());
    let mut expected = Vec::new();
    for role in PairRole::all() {
        let (top, bottom) = sides(&s, role);
        let revision = s.revision();
        let before = persistence::encode_documents(s.snapshot().unwrap()).unwrap();
        apply(&mut s, ADD_LAYER_PAIR, json!({"role":role.as_str(),"top":top,"bottom":bottom}));
        assert_eq!(s.revision(), revision + 1, "{role}");
        expected.push((role.as_str().to_owned(), top, bottom));
        assert_eq!(listed(&mut s), expected, "{role}");
        // One undo takes back exactly this pair, and redo restores it.
        let after = saved_board(&s);
        s.apply("edit.undo", &json!({})).unwrap();
        assert_eq!(persistence::encode_documents(s.snapshot().unwrap()).unwrap(), before, "{role}");
        s.apply("edit.redo", &json!({})).unwrap();
        assert_eq!(saved_board(&s), after, "{role}");
    }
    assert_eq!(expected.len(), 9);
    // All nine kinds save and reopen unchanged, in the setup and in the listing.
    let documents = saved_board(&s);
    let reopened = persistence::decode_documents(&documents).unwrap();
    assert_eq!(reopened.board_setup(), s.project().unwrap().board_setup());
    assert_eq!(reopened.board_setup().unwrap().layer_pairs().len(), 9);
    let mut opened = Session::default();
    opened.open_snapshot(reopened);
    assert_eq!(listed(&mut opened), expected);
    let board: Value = serde_json::from_slice(&documents[&persistence::test_board_path(&documents)]).unwrap();
    let saved: Vec<_> = board["setup"]["layer_pairs"].as_array().unwrap().iter().map(|pair| pair["role"].as_str().unwrap()).collect();
    assert_eq!(saved, PairRole::all().map(PairRole::as_str).collect::<Vec<_>>());
    // Inspection shows the pairs with the setup.
    assert_eq!(s.inspect()["project"]["board"]["setup"]["layer_pairs"].as_array().map(Vec::len), Some(9));
    // Removal by either layer of a pair takes out that pair alone, as one undo step.
    for (index, (role, top, bottom)) in expected.clone().into_iter().enumerate() {
        let layer = if index % 2 == 0 { bottom } else { top };
        let revision = s.revision();
        apply(&mut s, REMOVE_LAYER_PAIR, json!({"layer":layer}));
        assert_eq!(s.revision(), revision + 1, "{role}");
        assert_eq!(listed(&mut s), expected[index + 1..], "{role}");
        saved_board(&s);
    }
    assert_eq!(saved_board(&s), original);
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(listed(&mut s), expected[8..]);
}

/// A layer can be in at most one pair; that, a layer unfit for the role, a layer on the wrong
/// side, a layer paired with itself and unknown layers are refused and change nothing.
#[test]
fn a_layer_is_in_at_most_one_pair() {
    let mut s = paired_board();
    let candidate = s.project().unwrap().board_setup().unwrap().with_added_technical_layer(
        "Back silkscreen 2".into(),
        LayerPurpose::Silkscreen,
        Some(Side::Back),
    );
    apply(&mut s, SET_BOARD_SETUP, json!({"setup":candidate.unwrap()}));
    let (front, back, second) = (id(&s, "Front silkscreen"), id(&s, "Back silkscreen"), id(&s, "Back silkscreen 2"));
    apply(&mut s, ADD_LAYER_PAIR, json!({"role":"silkscreen","top":front,"bottom":back}));
    let revision = s.revision();
    let pair = |role: &str, top: Uuid, bottom: Uuid| json!({"role":role,"top":top,"bottom":bottom,"expected_revision":revision});
    let twice = "layer Front silkscreen is already in a layer pair; a layer can be in at most one pair";
    reject_because(&mut s, ADD_LAYER_PAIR, pair("silkscreen", front, second), twice);
    reject_because(&mut s, ADD_LAYER_PAIR, pair("silkscreen", front, back), twice);
    let (front_mechanical, back_mechanical) = (id(&s, "Front mechanical"), id(&s, "Back mechanical"));
    let (front_paste, back_mask) = (id(&s, "Front paste"), id(&s, "Back mask"));
    reject_because(&mut s, ADD_LAYER_PAIR, pair("mechanical", front_mechanical, back), "layer Back silkscreen cannot stand in a mechanical pair");
    reject_because(&mut s, ADD_LAYER_PAIR, pair("mechanical", back_mechanical, front_mechanical), "the top layer must be a front layer");
    reject_because(&mut s, ADD_LAYER_PAIR, pair("mechanical", back_mechanical, back_mechanical), "a layer cannot be paired with itself");
    reject_because(&mut s, ADD_LAYER_PAIR, pair("paste", front_paste, back_mask), "layer Back mask cannot stand in a paste pair");
    // The setup command refuses the same pair list.
    let mut doubled = setup(&s);
    doubled["layer_pairs"].as_array_mut().unwrap().push(json!({"role":"silkscreen","top":front,"bottom":second}));
    reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":doubled,"expected_revision":revision}), twice);
    // A saved board with the same layer in two pairs does not open.
    let documents = saved_board(&s);
    let path = persistence::test_board_path(&documents);
    let mut board: Value = serde_json::from_slice(&documents[&path]).unwrap();
    board["setup"]["layer_pairs"].as_array_mut().unwrap().push(json!({"role":"silkscreen","top":front,"bottom":second}));
    let mut loaded = documents.clone();
    loaded.insert(path, serde_json::to_vec_pretty(&board).unwrap());
    refused_because(&loaded, twice);
    // Unknown layers, unknown roles and unpaired layers change nothing either.
    for (command, params, code) in [
        (ADD_LAYER_PAIR, pair("silkscreen", Uuid::from_u128(77), second), crate::error_codes::ErrorCode::NotFound),
        (ADD_LAYER_PAIR, pair("legend", front, second), crate::error_codes::ErrorCode::InvalidParams),
        (REMOVE_LAYER_PAIR, json!({"layer":second,"expected_revision":revision}), crate::error_codes::ErrorCode::NotFound),
    ] {
        let saved = persistence::encode_documents(s.snapshot().unwrap()).unwrap();
        let error = s.apply(command, &params).unwrap_err();
        assert_eq!(error.code(), code, "{params}: {error}");
        assert_eq!(s.revision(), revision);
        assert_eq!(persistence::encode_documents(s.snapshot().unwrap()).unwrap(), saved);
    }
    assert_eq!(listed(&mut s), [("silkscreen".to_owned(), front, back)]);
}

/// A setup edit that omits the pairs keeps them while both layers remain, drops a pair whose
/// layer it removes, and an explicit empty list removes them all; each is one undo step.
#[test]
fn setup_edits_keep_pairs_unless_their_layers_go() {
    let mut s = paired_board();
    let (front, back) = (id(&s, "Front mechanical"), id(&s, "Back mechanical"));
    apply(&mut s, ADD_LAYER_PAIR, json!({"role":"mechanical","top":front,"bottom":back}));
    let (front_silkscreen, back_silkscreen) = (id(&s, "Front silkscreen"), id(&s, "Back silkscreen"));
    apply(&mut s, ADD_LAYER_PAIR, json!({"role":"silkscreen","top":front_silkscreen,"bottom":back_silkscreen}));
    let pairs = s.project().unwrap().board_setup().unwrap().layer_pairs().to_vec();
    let mut renamed = setup(&s);
    renamed.as_object_mut().unwrap().remove("layer_pairs");
    layer(&mut renamed, "Front mechanical")["name"] = json!("Front dimensions");
    apply(&mut s, SET_BOARD_SETUP, json!({"setup":renamed}));
    assert_eq!(s.project().unwrap().board_setup().unwrap().layer_pairs(), pairs);
    let mut removed = setup(&s);
    removed.as_object_mut().unwrap().remove("layer_pairs");
    removed["layers"].as_array_mut().unwrap().retain(|layer| layer["name"] != "Back mechanical");
    apply(&mut s, SET_BOARD_SETUP, json!({"setup":removed}));
    assert_eq!(listed(&mut s).iter().map(|pair| pair.0.as_str()).collect::<Vec<_>>(), ["silkscreen"]);
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(s.project().unwrap().board_setup().unwrap().layer_pairs(), pairs);
    let mut cleared = setup(&s);
    cleared["layer_pairs"] = json!([]);
    apply(&mut s, SET_BOARD_SETUP, json!({"setup":cleared}));
    assert!(listed(&mut s).is_empty());
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(s.project().unwrap().board_setup().unwrap().layer_pairs(), pairs);
}

/// Pairs alone need board format 101, which every earlier board format refuses.
#[test]
fn pairs_are_saved_in_board_format_101() {
    let mut s = session(2);
    // `saved_board` checks the header: the current format without pairs, format 101 with them.
    let plain = saved_board(&s);
    let (front, back) = (id(&s, "Front paste"), id(&s, "Back paste"));
    apply(&mut s, ADD_LAYER_PAIR, json!({"role":"paste","top":front,"bottom":back}));
    let documents = saved_board(&s);
    refused_because(&with_board_format(&documents, persistence::CURRENT_BOARD_FORMAT), "layer_pairs requires board format pcbcraft-board/101");
    refused_because(&with_board_format(&plain, persistence::LAYER_ROLE_BOARD_FORMAT), "that format requires one");
}

/// A synthetic board with fifteen role-bearing layers and six pairs, among them pairs of
/// mechanical layers that declare their role, reads and writes back byte for byte, and a setup
/// profile carries the same pairs.
#[test]
fn fifteen_roles_and_six_pairs_round_trip_unchanged() {
    let mut s = session(2);
    let mut candidate = setup(&s);
    let mut next = 0x5e70_0000_u128;
    let mut layer_id = || {
        next += 1;
        Uuid::from_u128(next)
    };
    let mut pairs = Vec::new();
    for (role, pair) in [
        ("assembly", Some("assembly")),
        ("courtyard", Some("courtyard")),
        ("body_3d", Some("body_3d")),
        ("fabrication_notes", Some("fabrication")),
        ("glue", Some("adhesive")),
        ("dimensions", Some("mechanical")),
        ("keep_out", None),
    ] {
        let (top, bottom) = (layer_id(), layer_id());
        for (id, side) in [(top, "front"), (bottom, "back")] {
            candidate["layers"]
                .as_array_mut()
                .unwrap()
                .push(json!({"id":id,"name":format!("Mechanical {side} {role}"),"purpose":"mechanical","side":side,"role":role}));
        }
        if let Some(pair) = pair {
            pairs.push(json!({"role":pair,"top":top,"bottom":bottom}));
        }
    }
    candidate["layers"].as_array_mut().unwrap().push(json!({"id":layer_id(),"name":"Assembly notes","purpose":"user","role":"assembly_notes"}));
    candidate["layer_pairs"] = json!(pairs);
    apply(&mut s, SET_BOARD_SETUP, json!({"setup":candidate}));
    let setup = s.project().unwrap().board_setup().unwrap().clone();
    assert_eq!(setup.layers().iter().filter(|layer| layer.role.is_some()).count(), 15);
    assert_eq!(setup.layer_pairs().len(), 6);
    let documents = saved_board(&s);
    let reopened = persistence::decode_documents(&documents).unwrap();
    assert_eq!(reopened.board_setup(), Some(&setup));
    assert_eq!(persistence::encode_documents(reopened).unwrap(), documents);
    let profile = SetupProfile::new("Paired".into(), setup.clone(), crate::board::silkscreen::Settings::default()).unwrap();
    let encoded = profile.encode().unwrap();
    let read = SetupProfile::decode(&encoded).unwrap();
    assert_eq!(read.setup, setup);
    assert_eq!(read.encode().unwrap(), encoded);
}

/// Saved role tokens are the published list; maps and other spellings are refused.
#[test]
fn pair_role_tokens_are_strict() {
    let tokens: Vec<_> = PairRole::all().map(PairRole::as_str).collect();
    assert_eq!(tokens, PairRole::tokens().collect::<Vec<_>>());
    assert_eq!(PairRole::schema()["enum"], json!(tokens));
    for role in PairRole::all() {
        assert_eq!(PairRole::parse(role.as_str()), Some(role));
        assert_eq!(serde_json::from_value::<PairRole>(json!(role.as_str())).unwrap(), role);
        assert!(serde_json::from_value::<PairRole>(json!({(role.as_str()):null})).is_err());
    }
    for other in ["", "Assembly", "legend", "body3d"] {
        assert!(PairRole::parse(other).is_none(), "{other}");
    }
    assert_eq!(BoardSetup::schema()["properties"]["layer_pairs"]["items"]["properties"]["role"], PairRole::schema());
}

/// Empty `layer_pairs` arrays are refused on load, hatched zones coexist with pairs in format 101
/// and step back to format 95 when the last pair is removed, `pad_override_format` stays preserved
/// through format 101, and metered encoding matches direct document encoding byte for byte.
#[test]
fn empty_layer_pairs_hatched_zone_pad_override_and_metered_save() {
    let mut s = session(2);
    let plain = saved_board(&s);
    let path = persistence::test_board_path(&plain);

    // An empty layer_pairs array in board.json is refused under both format 101 and earlier headers.
    let mut empty_in_59 = plain.clone();
    let mut board_json: Value = serde_json::from_slice(&plain[&path]).unwrap();
    board_json["setup"]["layer_pairs"] = json!([]);
    empty_in_59.insert(path.clone(), serde_json::to_vec(&board_json).unwrap());
    refused_because(&empty_in_59, "layer_pairs requires board format pcbcraft-board/101");

    let mut empty_in_101 = plain.clone();
    board_json["format"] = json!(persistence::LAYER_ROLE_BOARD_FORMAT);
    empty_in_101.insert(path.clone(), serde_json::to_vec(&board_json).unwrap());
    refused_because(&empty_in_101, "layer_pairs must be omitted when empty");

    // Add a hatched copper zone (format 95) and a layer pair (format 101), then remove the pair.
    apply(&mut s, crate::PLACE_RESISTOR, json!({"x_nm":0,"y_nm":0}));
    apply(&mut s, crate::PLACE_RESISTOR, json!({"x_nm":25_400_000,"y_nm":0}));
    let symbols: Vec<String> = s.project().unwrap().symbols().iter().map(|symbol| symbol.id().to_owned()).collect();
    apply(&mut s, crate::CONNECT_PINS, json!({"from":{"symbol":symbols[0],"terminal":"1"},"to":{"symbol":symbols[1],"terminal":"1"}}));
    let copper = s.project().unwrap().board_setup().unwrap().copper_stack().next().unwrap().layer;
    let anchor = s.project().unwrap().inspect_net_registry().unwrap()["nets"][0]["anchor"].clone();
    let points = json!([{"x_nm":0,"y_nm":0},{"x_nm":10_000_000,"y_nm":0},{"x_nm":10_000_000,"y_nm":10_000_000},{"x_nm":0,"y_nm":10_000_000}]);
    apply(&mut s, crate::board::zones::ADD_ZONE, json!({"layer":copper,"points":points,"target":{"kind":"derived","anchor":anchor}}));
    let zone = s.project().unwrap().board.zones[0].clone();
    let options = crate::board::zones::Options {
        hatch: Some(crate::board::zones::Hatch { line_width_nm: 250_000, gap_nm: 1_000_000, angle_mdeg: 45_000 }),
        ..zone.options
    };
    apply(&mut s, crate::board::zones::SET_ZONE, json!({"zone":zone.id,"options":options}));
    let hatched_only = persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&hatched_only[&path]).unwrap()["format"], "pcbcraft-board/95");

    let (front, back) = (id(&s, "Front paste"), id(&s, "Back paste"));
    apply(&mut s, ADD_LAYER_PAIR, json!({"role":"paste","top":front,"bottom":back}));
    let both = persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&both[&path]).unwrap()["format"], persistence::LAYER_ROLE_BOARD_FORMAT);
    let reopened = persistence::decode_documents(&both).unwrap();
    assert_eq!(persistence::encode_documents(reopened).unwrap(), both);

    // Metered DocumentsEncoder steps one record at a time and emits identical bytes for format 101 pairs.
    let mut encoder = persistence::DocumentsEncoder::new(s.snapshot().unwrap());
    let metered = loop {
        if let Some(done) = encoder.step(1).unwrap() {
            break done;
        }
    };
    assert_eq!(metered, both);

    // pad_override_format stays true when a pair lifts the board to format 101.
    let mut marked = (*s.snapshot().unwrap()).clone();
    std::sync::Arc::make_mut(&mut marked.board).pad_override_format = true;
    let marked_docs = persistence::encode_documents(std::sync::Arc::new(marked)).unwrap();
    assert!(persistence::decode_documents(&marked_docs).unwrap().board.pad_override_format);

    // Removing the pair returns the board to format 95 with the hatched zone intact.
    apply(&mut s, REMOVE_LAYER_PAIR, json!({"layer":front}));
    assert_eq!(persistence::encode_documents(s.snapshot().unwrap()).unwrap(), hatched_only);
}

/// Change just one purpose token without reformatting the board or touching the pair role.
fn replace_purpose(documents: &mut persistence::Documents, name: &str, purpose: &str, replacement: &str) {
    let path = persistence::test_board_path(documents);
    let mut text = String::from_utf8(documents[&path].clone()).unwrap();
    let start = text.find(&format!("\"{name}\"")).unwrap();
    let token = format!("\"{purpose}\"");
    let offset = text[start..].find(&token).unwrap() + start;
    text.replace_range(offset..offset + token.len(), &format!("\"{replacement}\""));
    documents.insert(path, text.into_bytes());
}

/// An independent drawing role need not qualify a plain user layer for the saved technical pair.
#[test]
fn saved_pair_keeps_independent_drawing_role_when_purpose_is_unknown() {
    for role in [PairRole::Fabrication, PairRole::Silkscreen, PairRole::Mask, PairRole::Paste, PairRole::Adhesive] {
        let mut s = paired_board();
        let (top, bottom) = sides(&s, role);
        let name = format!("Front {role}");
        let mut candidate = setup(&s);
        layer(&mut candidate, &name)["role"] = json!("dimensions");
        apply(&mut s, SET_BOARD_SETUP, json!({"setup":candidate}));
        apply(&mut s, ADD_LAYER_PAIR, json!({"role":role,"top":top,"bottom":bottom}));
        let mut documents = saved_board(&s);
        replace_purpose(&mut documents, &name, role.as_str(), "Vendor-Fab.v2");

        let reopened = persistence::decode_documents(&documents).unwrap();
        let read = reopened.board_setup().unwrap();
        assert!(read.layer_warnings().iter().any(|w| w.contains(&name) && w.contains("Vendor-Fab.v2")));
        assert_eq!(read.layer_pairs(), &[LayerPair { role, top, bottom }]);
        assert_eq!(persistence::encode_documents(reopened.clone()).unwrap(), documents);

        let mut opened = Session::default();
        opened.open_snapshot(reopened);
        let mut renamed = setup(&opened);
        layer(&mut renamed, "Back mechanical")["name"] = json!("Back notes");
        apply(&mut opened, SET_BOARD_SETUP, json!({"setup":renamed}));
        assert_eq!(listed(&mut opened), [(role.to_string(), top, bottom)]);
        let mut inspected = setup(&opened);
        let kept = layer(&mut inspected, &name);
        assert_eq!(kept["purpose"], "Vendor-Fab.v2");
        assert_eq!(kept["role"], "dimensions");
        saved_board(&opened);

        apply(&mut opened, REMOVE_LAYER_PAIR, json!({"layer":top}));
        let revision = opened.revision();
        reject_because(
            &mut opened,
            ADD_LAYER_PAIR,
            json!({"role":role,"top":top,"bottom":bottom,"expected_revision":revision}),
            &format!("layer {name} cannot stand in a {role} pair"),
        );
    }
}

/// A saved pair whose endpoint has an unknown purpose and no explicit role still opens with the
/// named warning, preserves the pair across unrelated edits and re-encodes byte-identically,
/// without weakening known-purpose, side or uniqueness checks or allowing incompatible new pairs.
#[test]
fn saved_pair_with_unknown_endpoint_purpose_round_trips_without_authorizing_new_pairs() {
    let mut s = paired_board();
    let (front, back) = (id(&s, "Front assembly"), id(&s, "Back assembly"));
    let (front_silk, back_silk) = (id(&s, "Front silkscreen"), id(&s, "Back silkscreen"));
    apply(&mut s, ADD_LAYER_PAIR, json!({"role":"assembly","top":front,"bottom":back}));
    let mut modified = saved_board(&s);
    replace_purpose(&mut modified, "Front assembly", "assembly", "Vendor-Assembly.v2");
    let path = persistence::test_board_path(&modified);
    let parsed: Value = serde_json::from_slice(&modified[&path]).unwrap();
    let find_layer = |name: &str| parsed["setup"]["layers"].as_array().unwrap().iter().find(|l| l["name"] == name).unwrap();
    assert_eq!(find_layer("Front assembly")["purpose"], "Vendor-Assembly.v2");
    assert_eq!(find_layer("Front assembly").get("role"), None);
    assert_eq!(find_layer("Back assembly")["purpose"], "assembly");
    assert_eq!(parsed["setup"]["layer_pairs"][0]["role"], "assembly");

    let reopened = persistence::decode_documents(&modified).unwrap();
    let read = reopened.board_setup().unwrap();
    assert!(read.layer_warnings().iter().any(|w| w.contains("Front assembly") && w.contains("Vendor-Assembly.v2")));
    assert_eq!(read.layer_pairs(), &[LayerPair { role: PairRole::Assembly, top: front, bottom: back }]);
    assert_eq!(persistence::encode_documents(reopened.clone()).unwrap(), modified);

    // An assembly layer, unlike a fabrication layer, cannot have an independent known role.
    let mut conflicting = parsed.clone();
    layer(&mut conflicting["setup"], "Front assembly")["role"] = json!("dimensions");
    let mut conflicting_docs = modified.clone();
    conflicting_docs.insert(path.clone(), serde_json::to_vec_pretty(&conflicting).unwrap());
    refused_because(&conflicting_docs, "layer Front assembly cannot stand in a assembly pair");

    // Side, uniqueness and known-purpose compatibility checks stay enforced on load.
    let mut wrong_side = parsed.clone();
    layer(&mut wrong_side["setup"], "Front assembly")["side"] = json!("back");
    let mut wrong_side_docs = modified.clone();
    wrong_side_docs.insert(path.clone(), serde_json::to_vec_pretty(&wrong_side).unwrap());
    refused_because(&wrong_side_docs, "the top layer must be a front layer");

    let mut duplicate = parsed.clone();
    duplicate["setup"]["layer_pairs"].as_array_mut().unwrap().push(json!({"role":"mechanical","top":front,"bottom":id(&s, "Back mechanical")}));
    let mut duplicate_docs = modified.clone();
    duplicate_docs.insert(path.clone(), serde_json::to_vec_pretty(&duplicate).unwrap());
    refused_because(&duplicate_docs, "layer Front assembly is already in a layer pair; a layer can be in at most one pair");

    let mut known_user = parsed;
    layer(&mut known_user["setup"], "Front assembly")["purpose"] = json!("user");
    let mut known_user_docs = modified.clone();
    known_user_docs.insert(path.clone(), serde_json::to_vec_pretty(&known_user).unwrap());
    refused_because(&known_user_docs, "layer Front assembly cannot stand in a assembly pair");

    // Subsequent unrelated edits preserve the existing opaque pair and its unknown purpose.
    let mut opened = Session::default();
    opened.open_snapshot(reopened);
    assert_eq!(listed(&mut opened), [("assembly".to_owned(), front, back)]);

    let mut renamed = setup(&opened);
    renamed.as_object_mut().unwrap().remove("layer_pairs");
    layer(&mut renamed, "Front silkscreen")["name"] = json!("Front silk");
    apply(&mut opened, SET_BOARD_SETUP, json!({"setup":renamed}));
    assert_eq!(listed(&mut opened), [("assembly".to_owned(), front, back)]);

    let mut inspected = setup(&opened);
    layer(&mut inspected, "Front silk")["name"] = json!("Front silkscreen");
    apply(&mut opened, SET_BOARD_SETUP, json!({"setup":inspected}));
    assert_eq!(listed(&mut opened), [("assembly".to_owned(), front, back)]);
    assert_eq!(persistence::encode_documents(opened.snapshot().unwrap()).unwrap(), modified);

    apply(&mut opened, ADD_LAYER_PAIR, json!({"role":"silkscreen","top":front_silk,"bottom":back_silk}));
    assert_eq!(listed(&mut opened), [("assembly".to_owned(), front, back), ("silkscreen".to_owned(), front_silk, back_silk)]);
    apply(&mut opened, REMOVE_LAYER_PAIR, json!({"layer":front_silk}));
    assert_eq!(listed(&mut opened), [("assembly".to_owned(), front, back)]);

    // Removing the opaque pair succeeds; re-creating an incompatible new pair with it is refused.
    apply(&mut opened, REMOVE_LAYER_PAIR, json!({"layer":front}));
    assert!(listed(&mut opened).is_empty());
    let revision = opened.revision();
    reject_because(
        &mut opened,
        ADD_LAYER_PAIR,
        json!({"role":"assembly","top":front,"bottom":back,"expected_revision":revision}),
        "layer Front assembly cannot stand in a assembly pair",
    );
    reject_because(
        &mut opened,
        ADD_LAYER_PAIR,
        json!({"role":"silkscreen","top":front,"bottom":back_silk,"expected_revision":revision}),
        "layer Front assembly cannot stand in a silkscreen pair",
    );
    let mut new_via_setup = setup(&opened);
    new_via_setup["layer_pairs"] = json!([{"role":"assembly","top":front,"bottom":back}]);
    reject_because(
        &mut opened,
        SET_BOARD_SETUP,
        json!({"setup":new_via_setup,"expected_revision":revision}),
        "layer Front assembly cannot stand in a assembly pair",
    );
}
