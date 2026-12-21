//! Drawing purposes and roles use the ordinary board and library codecs.
use super::*;
use crate::board::{definition, layer_role::LayerRole, user_artwork};

#[test]
fn sided_layer_roles_round_trip_and_unknown_purposes_are_reported() {
    let mut s = session(2);
    let original = saved_board(&s);
    let mut candidate = s.project().unwrap().board_setup().unwrap().clone();
    for purpose in [LayerPurpose::Assembly, LayerPurpose::Body3d] {
        assert!(candidate.with_added_technical_layer("Missing side".into(), purpose, None).is_err());
        for side in [Side::Front, Side::Back] {
            candidate = candidate.with_added_technical_layer(format!("{side:?} {purpose:?}"), purpose, Some(side)).unwrap();
        }
    }
    let mut edit = json!(candidate);
    layer(&mut edit, "Front fabrication")["role"] = json!("fabrication_notes");
    apply(&mut s, SET_BOARD_SETUP, json!({"setup":edit}));
    // `saved_board` checks the board is written in format 101 and reads back to the same bytes.
    let documents = saved_board(&s);
    let reopened = persistence::decode_documents(&documents).unwrap();
    assert_eq!(reopened.board_setup(), s.project().unwrap().board_setup());
    let path = persistence::test_board_path(&documents);
    // The header the board had before refuses the new vocabulary, and format 101 requires it.
    refused_because(&with_format(&documents, &path, persistence::CURRENT_BOARD_FORMAT), "require board format pcbcraft-board/101");
    refused_because(&with_format(&original, &path, persistence::LAYER_ROLE_BOARD_FORMAT), "that format requires one");
    let mut unknown = documents.clone();
    let text = String::from_utf8(documents[&path].clone()).unwrap();
    assert_eq!(text.matches("\"assembly\"").count(), 2);
    assert_eq!(text.matches("\"body_3d\"").count(), 2);
    // Purpose text this build cannot keep is refused on load, naming the layer.
    for bad in [String::new(), " padded ".into(), "bell\\u0007".into(), "a".repeat(81)] {
        let mut refused = documents.clone();
        refused.insert(path.clone(), text.replace("\"assembly\"", &format!("\"{bad}\"")).into_bytes());
        let error = persistence::decode_documents(&refused).unwrap_err();
        assert!(error.contains("Assembly: an unknown purpose must contain 1 to 80 characters"), "{bad:?}: {error}");
    }
    unknown.insert(
        path.clone(),
        text.replace("\"assembly\"", "\"Vendor-Assembly.v2\"").replace("\"fabrication_notes\"", "\"vendor_notes\"").into_bytes(),
    );
    // Unknown purposes, like the rest of this vocabulary, belong to format 101 alone.
    refused_because(&with_format(&unknown, &path, persistence::CURRENT_BOARD_FORMAT), "require board format pcbcraft-board/101");
    let reopened = persistence::decode_documents(&unknown).unwrap();
    let read = reopened.board_setup().unwrap();
    for side in [Side::Front, Side::Back] {
        let name = format!("{side:?} Assembly");
        let saved = read.layers().iter().find(|l| l.name == name).unwrap();
        assert_eq!(saved.purpose, LayerPurpose::User);
        assert_eq!(saved.side, Some(side));
        assert_eq!(saved.unknown_purpose.as_deref(), Some("Vendor-Assembly.v2"));
        assert!(read.layer_warnings().iter().any(|w| w.contains(&name) && w.contains("Vendor-Assembly.v2")));
    }
    assert_eq!(persistence::encode_documents(reopened.clone()).unwrap(), unknown);
    let mut opened = Session::default();
    opened.open_snapshot(reopened);
    let warnings = opened.inspect()["project"]["board"]["layer_warnings"].clone();
    assert_eq!(warnings.as_array().unwrap().len(), 3);
    assert!(warnings.to_string().contains("vendor_notes"));
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(saved_board(&s), original);

    // A setup read back from inspection keeps its unknown purposes through an ordinary edit.
    let mut inspected = setup(&opened);
    layer(&mut inspected, "Front Assembly")["name"] = json!("Front Assembly Drawing");
    apply(&mut opened, SET_BOARD_SETUP, json!({"setup":inspected}));
    let edited = opened.project().unwrap().board_setup().unwrap();
    let kept = edited.layers().iter().find(|l| l.name == "Front Assembly Drawing").unwrap();
    assert_eq!((kept.purpose, kept.unknown_purpose.as_deref()), (LayerPurpose::User, Some("Vendor-Assembly.v2")));
    let resaved = persistence::encode_documents(opened.snapshot().unwrap()).unwrap();
    let board = String::from_utf8(resaved[&path].clone()).unwrap();
    assert_eq!(board.matches("\"Vendor-Assembly.v2\"").count(), 2);
    // Other text on that layer, or the same text on another layer, is new input and is refused.
    let mut changed = setup(&opened);
    layer(&mut changed, "Front Assembly Drawing")["purpose"] = json!("Vendor-Assembly.v3");
    let revision = opened.revision();
    reject_because(
        &mut opened,
        SET_BOARD_SETUP,
        json!({"setup":changed,"expected_revision":revision}),
        "layer Front Assembly Drawing: unknown purpose \"Vendor-Assembly.v3\"",
    );
    let mut moved = setup(&opened);
    layer(&mut moved, "Front fabrication")["purpose"] = json!("Vendor-Assembly.v2");
    reject_because(
        &mut opened,
        SET_BOARD_SETUP,
        json!({"setup":moved,"expected_revision":revision}),
        "layer Front fabrication: unknown purpose \"Vendor-Assembly.v2\"",
    );
}

/// The same documents with only the board header changed.
fn with_format(documents: &persistence::Documents, path: &str, format: &str) -> persistence::Documents {
    let mut board: Value = serde_json::from_slice(&documents[path]).unwrap();
    board["format"] = json!(format);
    let mut changed = documents.clone();
    changed.insert(path.to_owned(), serde_json::to_vec_pretty(&board).unwrap());
    changed
}

/// Every command that accepts a setup refuses a purpose outside the published list, naming the
/// layer and the text, and leaves the project unchanged.
#[test]
fn commands_refuse_purposes_outside_the_list() {
    let reason = "layer Front fabrication: unknown purpose \"vendor-glue\"";
    let mut draft = setup(&session(2));
    layer(&mut draft, "Front fabrication")["purpose"] = json!("vendor-glue");

    let mut s = session(2);
    let mut edit = setup(&s);
    layer(&mut edit, "Front fabrication")["purpose"] = json!("vendor-glue");
    let revision = s.revision();
    reject_because(&mut s, SET_BOARD_SETUP, json!({"setup":edit.clone(),"expected_revision":revision}), reason);
    reject_because(&mut s, crate::PREVIEW_BOARD_SETUP, json!({"setup":edit,"expected_revision":revision}), reason);

    let mut fresh = Session::default();
    fresh.apply("project.new", &json!({"create_board":true})).unwrap();
    let revision = fresh.revision();
    reject_because(&mut fresh, INITIALIZE_BOARD_SETUP, json!({"copper_layers":2,"setup":draft.clone(),"expected_revision":revision}), reason);

    let mut boardless = Session::default();
    boardless.apply("project.new", &json!({})).unwrap();
    let revision = boardless.revision();
    reject_because(&mut boardless, crate::board::identity::CREATE_BOARD, json!({"setup":draft,"expected_revision":revision}), reason);
}

#[test]
fn footprint_layer_roles_require_their_format_and_keep_unknown_tokens() {
    let mut footprint = (*definition::basic_components("resistor-0603").unwrap()).clone();
    for token in LayerRole::known_tokens().chain(["vendor_glue_2"]) {
        footprint.user_layers.push(user_artwork::Layer {
            id: token.replace('_', "-"),
            name: token.into(),
            visibility: user_artwork::Visibility::Board,
            role: Some(LayerRole::parse(token).unwrap()),
        });
    }
    assert!(definition::write_saved(&footprint).is_err());
    footprint.format = definition::ROLE_FORMAT.into();
    let bytes = definition::write_saved(&footprint).unwrap();
    let read = definition::read_saved(&bytes).unwrap();
    assert_eq!(read.user_layers, footprint.user_layers);
    assert_eq!(definition::write_saved(&read).unwrap(), bytes);
    assert_eq!(crate::board::layer_role::unknown(read.user_layers.iter().map(|layer| layer.role.as_ref())), ["vendor_glue_2"]);
}

#[test]
fn technical_layer_roles_keep_both_local_sides() {
    use crate::board::user_artwork::{Artwork, LayerRef, LocalSide, TechnicalPurpose};
    use crate::library_graphics::{Fill, Geometry, Graphic};
    use crate::schematic::Point;
    let mut footprint = (*definition::basic_components("resistor-0402").unwrap()).clone();
    for purpose in [TechnicalPurpose::Assembly, TechnicalPurpose::Body3d, TechnicalPurpose::Courtyard] {
        for side in [LocalSide::Mounting, LocalSide::Opposite] {
            footprint.layer_artwork.push(Artwork::Shape {
                layer: LayerRef::Technical { purpose, side },
                shape: Graphic {
                    geometry: Geometry::Line { from: Point { x_nm: 0, y_nm: 0 }, to: Point { x_nm: 1_000_000, y_nm: 0 } },
                    stroke_nm: 100_000,
                    fill: Fill::None,
                },
            });
        }
    }
    assert!(definition::write_saved(&footprint).is_err());
    footprint.format = definition::ROLE_FORMAT.into();
    let bytes = definition::write_saved(&footprint).unwrap();
    assert_eq!(*definition::read_saved(&bytes).unwrap(), footprint);
    library_item_needs_role_format(&footprint);
}

/// A library editor draft of a footprint with drawing-layer roles is written in library item
/// format 21, reopens to the same bytes, and an earlier item header refuses it.
fn library_item_needs_role_format(footprint: &definition::FootprintDefinition) {
    let item = crate::authoring::Item::edit_footprint(footprint).unwrap();
    let bytes = item.encode().unwrap();
    let mut saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["format"], "pcbcraft-library-item/21");
    assert_eq!(crate::authoring::Item::decode(&bytes).unwrap().encode().unwrap(), bytes);
    for older in ["pcbcraft-library-item/10", "pcbcraft-library-item/18", "pcbcraft-library-item/19"] {
        saved["format"] = json!(older);
        assert!(crate::authoring::Item::decode(&serde_json::to_vec(&saved).unwrap()).is_err(), "{older}");
    }
}

#[test]
fn library_items_with_user_layer_roles_need_their_format() {
    let mut footprint = (*definition::basic_components("resistor-0603").unwrap()).clone();
    let format = footprint.format.clone();
    footprint.user_layers.push(user_artwork::Layer {
        id: "notes".into(),
        name: "Notes".into(),
        visibility: user_artwork::Visibility::Board,
        role: Some(LayerRole::parse("fabrication_notes").unwrap()),
    });
    footprint.format = definition::ROLE_FORMAT.into();
    library_item_needs_role_format(&footprint);
    // Without a role the same layer keeps an earlier item format.
    footprint.user_layers[0].role = None;
    footprint.format = format;
    let item = crate::authoring::Item::edit_footprint(&footprint).unwrap();
    let saved: Value = serde_json::from_slice(&item.encode().unwrap()).unwrap();
    assert_ne!(saved["format"], "pcbcraft-library-item/21");
}

#[test]
fn castellated_footprint_with_layer_role_uses_role_format() {
    let mut footprint = (*definition::basic_components("header-1x02-254").unwrap()).clone();
    footprint.pads[0].castellated = true;
    footprint.user_layers.push(user_artwork::Layer {
        id: "assembly-notes".into(),
        name: "Assembly notes".into(),
        visibility: user_artwork::Visibility::Board,
        role: Some(LayerRole::parse("assembly_notes").unwrap()),
    });
    footprint.format = definition::CASTELLATED_FORMAT.into();
    assert!(definition::write_saved(&footprint).is_err());
    footprint.format = definition::ROLE_FORMAT.into();
    let bytes = definition::write_saved(&footprint).unwrap();
    assert_eq!(*definition::read_saved(&bytes).unwrap(), footprint);
    let item = crate::authoring::Item::edit_footprint(&footprint).unwrap();
    let exported = item.export_native().unwrap();
    assert_eq!(exported["format"], definition::ROLE_FORMAT);
    library_item_needs_role_format(&footprint);
}
