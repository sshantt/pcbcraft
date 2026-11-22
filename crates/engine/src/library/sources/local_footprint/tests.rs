use super::*;
use crate::{
    ASSIGN_FOOTPRINT, CommandError, INITIALIZE_UPDATE_BASELINE, PLACE_ASSIGNED_FOOTPRINT, PLACE_RESISTOR, Session,
    authoring::{
        Item as Draft, Kind as DraftKind, Primitive,
        publishing::{new_library, prepare},
    },
    board::definition::Source,
    library::{
        parts::{
            CATEGORY_FORMAT, Category, CategoryBinding, Field, FieldType, MANUFACTURER_PART_FORMAT, ManufacturerPart, PART_FORMAT, Package,
            PartDefinition, Value as PartValue,
        },
        sources::{APPLY_LOCAL_FOOTPRINT, Documents, LOAD, PREVIEW_LOCAL_FOOTPRINT, REMOVE, RESOLVE_PART, manufacturer_digest},
    },
    part_instances::{PLACE_PART, SET_PART},
    persistence::{decode_documents, decode_packed, encode_documents, encode_packed},
};
use std::collections::BTreeMap;

const LIB: &str = "connector-demo";
const LICENSE: &str = "MIT OR Apache-2.0";

/// Build a native footprint JSON document with two electrical pads ("1" and "2").
fn make_footprint_doc(id: &str, name: &str, pad_width_nm: i64) -> String {
    let mut item = Draft::new(DraftKind::Footprint).unwrap();
    item.library = LIB.into();
    item.id = id.into();
    item.revision = 1;
    item.name = name.into();
    item.license = LICENSE.into();
    for primitive in item.objects.values_mut() {
        if let Primitive::Pad { pad } = primitive {
            pad.width_nm = pad_width_nm;
        }
    }
    serde_json::to_string_pretty(&item.export_native().unwrap()).unwrap()
}

/// Build an external native library containing a two-package connector part, its category,
/// fixed parameters, and an orderable manufacturer part for the `"std"` package.
fn native_connector_library() -> Documents {
    let source = Source { kind: "manual".into(), reference: "Connector datasheet rev A".into(), locator: "https://example.invalid/conn".into() };
    let category = Category {
        format: CATEGORY_FORMAT.into(),
        library: LIB.into(),
        id: "connector".into(),
        revision: 1,
        name: "Connector".into(),
        license: LICENSE.into(),
        fields: BTreeMap::from([("connector-demo:pitch".into(), Field { name: "Pitch".into(), value_type: FieldType::Text {} })]),
    };
    let part = PartDefinition {
        format: PART_FORMAT.into(),
        library: LIB.into(),
        id: "conn-2p".into(),
        revision: 1,
        name: "2-pin Board Connector".into(),
        license: LICENSE.into(),
        source: source.clone(),
        symbol: Some(Reference { library: "basic-components".into(), id: "resistor".into(), revision: 3 }),
        category: Some(CategoryBinding { definition: category.reference(), primary_value: None }),
        fixed_parameters: BTreeMap::from([("connector-demo:pitch".into(), PartValue::Text { value: "2.54 mm".into() })]),
        packages: BTreeMap::from([
            (
                "std".into(),
                Package {
                    name: "Standard".into(),
                    footprint: Reference { library: LIB.into(), id: "conn-std".into(), revision: 1 },
                    mapping: BTreeMap::from([("1".into(), vec!["1".into()]), ("2".into(), vec!["2".into()])]),
                    unconnected_pads: Vec::new(),
                },
            ),
            (
                "alt".into(),
                Package {
                    name: "Alternate".into(),
                    footprint: Reference { library: LIB.into(), id: "conn-alt".into(), revision: 1 },
                    mapping: BTreeMap::from([("1".into(), vec!["1".into()]), ("2".into(), vec!["2".into()])]),
                    unconnected_pads: Vec::new(),
                },
            ),
        ]),
        terminal_ratings: BTreeMap::new(),
        description: None,
        keywords: Vec::new(),
        links: Vec::new(),
    };
    let mpn = ManufacturerPart {
        format: MANUFACTURER_PART_FORMAT.into(),
        library: LIB.into(),
        id: "conn-2p-mpn".into(),
        revision: 1,
        name: "Vendor 2-pin Connector".into(),
        license: LICENSE.into(),
        source,
        manufacturer: "ExampleConn".into(),
        mpn: "EC-2P-STD".into(),
        part: part.reference(),
        package: "std".into(),
        datasheet: None,
        specifications: BTreeMap::new(),
    };
    Documents::from([
        ("library.json".into(), new_library(LIB, "Connector Demo", LICENSE).unwrap()),
        ("categories/connector.json".into(), serde_json::to_string_pretty(&category).unwrap()),
        ("footprints/conn-std.json".into(), make_footprint_doc("conn-std", "Connector Standard", 1_000_000)),
        ("footprints/conn-alt.json".into(), make_footprint_doc("conn-alt", "Connector Alternate", 1_200_000)),
        ("parts/conn-2p.json".into(), serde_json::to_string_pretty(&part).unwrap()),
        ("manufacturer-parts/conn-2p-mpn.json".into(), serde_json::to_string_pretty(&mpn).unwrap()),
    ])
}

/// Place two native connector instances onto a board and return their instance IDs.
fn two_connector_board(with_mpn: bool) -> (Session, Documents, String, String) {
    let docs = native_connector_library();
    let mut session = Session::default();
    assert!(!session.available(PREVIEW_LOCAL_FOOTPRINT));
    assert!(!session.available(APPLY_LOCAL_FOOTPRINT));
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    assert!(session.available(PREVIEW_LOCAL_FOOTPRINT));
    assert!(session.available(APPLY_LOCAL_FOOTPRINT));
    let loaded = session.execute(LOAD, &json!({"source":LIB,"documents":docs})).unwrap();
    let source = loaded.as_array().unwrap().iter().find(|s| s["source"] == LIB).unwrap();
    assert_eq!(source["problems"], json!([]));
    let resolved = session.execute(RESOLVE_PART, &json!({"library":LIB,"definition":"conn-2p","definition_revision":1})).unwrap();
    let mpn_record = session.libraries().manufacturer_part(&Reference { library: LIB.into(), id: "conn-2p-mpn".into(), revision: 1 }).unwrap();
    let mut ids = Vec::new();
    for (index, x_nm) in [0, 20_000_000].into_iter().enumerate() {
        let mut params = json!({
            "library": LIB,
            "definition": "conn-2p",
            "definition_revision": 1,
            "definition_digest": resolved["digest"],
            "package": "std",
            "x_nm": x_nm,
            "y_nm": 0,
            "expected_revision": session.revision(),
        });
        if with_mpn && index == 0 {
            params["manufacturer"] = json!(mpn_record.reference());
            params["manufacturer_digest"] = json!(manufacturer_digest(&mpn_record));
        }
        session.apply(PLACE_PART, &params).unwrap();
        let id = session.project().unwrap().components().last().unwrap().id();
        session.apply(PLACE_ASSIGNED_FOOTPRINT, &json!({"component":id,"x_nm":x_nm,"y_nm":0,"expected_revision":session.revision()})).unwrap();
        ids.push(id);
    }
    session.apply(INITIALIZE_UPDATE_BASELINE, &json!({"expected_revision":session.revision()})).unwrap();
    (session, docs, ids[0].clone(), ids[1].clone())
}

/// Fork the pinned footprint of `instance_id` and widen pad "1" by `delta_width_nm`.
fn forked_widened_footprint(session: &Session, instance_id: &str, delta_width_nm: i64) -> Draft {
    let project = session.project().unwrap();
    let ordinal = part_instance_key(instance_id).unwrap();
    let assignment = project.package_assignments().get(&ordinal).unwrap();
    let pinned = project.assignment_definition(&assignment.key()).unwrap();
    let mut draft = Draft::from_footprint(pinned).unwrap();
    for primitive in draft.objects.values_mut() {
        if let Primitive::Pad { pad } = primitive
            && pad.number == "1"
        {
            pad.width_nm += delta_width_nm;
        }
    }
    draft
}

/// Native part footprint customization derives a project-local footprint and part for one instance,
/// preserves symbol/category/fixed params/mappings/unrelated packages, leaves sibling instances and
/// external sources untouched, survives folder + archive offline roundtrips, and undoes in one step.
#[test]
fn native_part_local_footprint_variant_applies_roundtrips_and_undoes() {
    let (mut session, docs, first, second) = two_connector_board(false);
    let before = session.snapshot().unwrap();
    let before_bytes = encode_documents(before.clone()).unwrap();
    let before_rev = session.revision();
    let draft = forked_widened_footprint(&session, &first, 400_000);
    let draft_json = serde_json::to_value(&draft).unwrap();

    // Preview does not mutate snapshot, revision or history and reports pad delta.
    let preview = session.execute(PREVIEW_LOCAL_FOOTPRINT, &json!({"part_instance":first,"item":draft_json,"expected_revision":before_rev})).unwrap();
    assert_eq!(preview["applied"], false);
    assert_eq!(preview["revision"], before_rev);
    assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
    assert_eq!(preview["origin_footprint"], json!({"library":LIB,"kind":"footprint","id":"conn-std","revision":1}));
    assert_eq!(preview["origin_part"], json!({"library":LIB,"kind":"part","id":"conn-2p","revision":1}));
    assert_eq!(preview["package"], "std");
    assert!(preview["delta"].is_object());

    // Apply commits in one undo step.
    let applied = session.execute(APPLY_LOCAL_FOOTPRINT, &json!({"part_instance":first,"item":draft_json,"expected_revision":before_rev})).unwrap();
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["revision"], before_rev + 1);
    let local_lib = format!("project-{}", before.id().simple());
    assert_eq!(applied["local_footprint"]["library"], local_lib);
    assert_eq!(applied["local_footprint"]["revision"], 1);
    assert_eq!(applied["local_part"]["library"], local_lib);
    assert_eq!(applied["local_part"]["revision"], 1);
    assert!(applied["local_footprint"]["id"].as_str().unwrap().starts_with("footprint-"));
    assert!(applied["local_part"]["id"].as_str().unwrap().starts_with("part-"));

    let after = session.snapshot().unwrap();
    let first_ordinal = part_instance_key(&first).unwrap();
    let second_ordinal = part_instance_key(&second).unwrap();
    let first_part = after.components[&first_ordinal].part.as_ref().unwrap();
    let second_part = after.components[&second_ordinal].part.as_ref().unwrap();

    // Derived part preserves symbol, category, fixed parameters, mappings, and unrelated packages.
    let derived_part = &first_part.resolved.definition;
    assert_eq!(derived_part.library, local_lib);
    assert_eq!(derived_part.symbol, Some(Reference { library: "basic-components".into(), id: "resistor".into(), revision: 3 }));
    assert_eq!(derived_part.category.as_ref().unwrap().definition.id, "connector");
    assert_eq!(derived_part.fixed_parameters["connector-demo:pitch"], PartValue::Text { value: "2.54 mm".into() });
    assert!(derived_part.source.reference.contains("Fork of connector-demo/conn-2p r1"));
    assert_eq!(derived_part.packages["alt"].footprint, Reference { library: LIB.into(), id: "conn-alt".into(), revision: 1 });
    assert_eq!(derived_part.packages["std"].footprint.library, local_lib);
    assert_eq!(derived_part.packages["std"].footprint.id, applied["local_footprint"]["id"]);
    assert_eq!(derived_part.packages["std"].footprint.revision, 1);

    // Derived footprint keeps origin provenance and updated pad width.
    let derived_fp = &first_part.resolved.footprints["std"];
    assert!(derived_fp.source.reference.contains("Fork of connector-demo/conn-std r1"));
    assert_eq!(derived_fp.pads.iter().find(|p| p.number == "1").unwrap().width_nm, 1_400_000);

    // Sibling instance retains its original part and footprint unchanged.
    assert_eq!(second_part.resolved.definition.library, LIB);
    assert_eq!(second_part.resolved.definition.id, "conn-2p");
    assert_eq!(second_part.resolved.footprints["std"].library, LIB);
    assert_eq!(second_part.resolved.footprints["std"].pads.iter().find(|p| p.number == "1").unwrap().width_nm, 1_000_000);

    // Inventory classifies local records as Project-only; external publish rejects project-* targets.
    let inventory = Inventory::from_project(&after).unwrap();
    let local_fp_key =
        Key { library: local_lib.clone(), kind: Kind::Footprint, id: applied["local_footprint"]["id"].as_str().unwrap().into(), revision: 1 };
    assert_eq!(inventory.status(inventory.item(&local_fp_key).unwrap(), session.libraries()), "Project-only");
    assert!(new_library(&local_lib, "Reserved", LICENSE).is_err());
    let bad_manifest = json!({"format": crate::library::LIBRARY_FORMAT, "id": local_lib, "name": "Reserved", "license": LICENSE}).to_string();
    assert!(prepare(Arc::new(draft), &bad_manifest, 0, None, false).is_err());

    // External source catalog is untouched.
    let orig_fp = session
        .libraries()
        .item(&Key { library: LIB.into(), kind: Kind::Footprint, id: "conn-std".into(), revision: 1 })
        .unwrap()
        .footprint()
        .unwrap();
    assert_eq!(orig_fp.pads.iter().find(|p| p.number == "1").unwrap().width_nm, 1_000_000);

    // Folder and archive save/reopen offline roundtrip without the external library loaded.
    let folder = encode_documents(after.clone()).unwrap();
    let archive = encode_packed(after.clone()).unwrap();
    session.execute(REMOVE, &json!({"source":LIB})).unwrap();
    let reopened_folder = decode_documents(&folder).unwrap();
    let reopened_archive = decode_packed(&archive).unwrap().project;
    assert_eq!(encode_documents(reopened_folder).unwrap(), folder);
    assert_eq!(encode_packed(reopened_archive).unwrap(), archive);

    // Source documents map never mutated.
    assert_eq!(docs["footprints/conn-std.json"], native_connector_library()["footprints/conn-std.json"]);

    // One-step undo restores exact prior snapshot and redo restores the local variant.
    session.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before_bytes);
    session.apply("edit.redo", &Value::Null).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), folder);
}

/// An orderable MPN selection must be cleared explicitly before applying a local footprint variant.
#[test]
fn uncleared_mpn_is_refused_until_explicitly_cleared() {
    let (mut session, _, first, _) = two_connector_board(true);
    let draft_json = serde_json::to_value(forked_widened_footprint(&session, &first, 300_000)).unwrap();
    let rev = session.revision();
    let err = session.execute(APPLY_LOCAL_FOOTPRINT, &json!({"part_instance":first,"item":draft_json,"expected_revision":rev})).unwrap_err();
    assert!(matches!(&err, CommandError::InvalidParams(msg) if msg.contains("Clear the orderable manufacturer part selection")), "{err:?}");
    assert_eq!(session.revision(), rev);

    // Explicitly clear the MPN selection; applying the same local variant now succeeds.
    session.apply(SET_PART, &json!({"component":first,"manufacturer":null,"expected_revision":session.revision()})).unwrap();
    let applied =
        session.execute(APPLY_LOCAL_FOOTPRINT, &json!({"part_instance":first,"item":draft_json,"expected_revision":session.revision()})).unwrap();
    assert_eq!(applied["applied"], true);
    assert!(applied["local_part"].is_object());
}

/// Adding, removing or renumbering pads, passing a symbol item, or using a stale revision are refused.
#[test]
fn pad_identity_changes_wrong_kind_and_stale_revision_are_refused() {
    let (mut session, _, first, _) = two_connector_board(false);
    let rev = session.revision();
    let base_draft = forked_widened_footprint(&session, &first, 200_000);

    // Added pad refused.
    let mut authoring = crate::authoring::Session::new(base_draft.clone(), false).unwrap();
    let pad_id = base_draft.objects.iter().find_map(|(k, p)| matches!(p, Primitive::Pad { .. }).then_some(*k)).unwrap();
    authoring
        .execute(0, crate::authoring::Action::Duplicate { objects: vec![pad_id], offset: crate::schematic::Point { x_nm: 2_000_000, y_nm: 0 } })
        .unwrap();
    let added = authoring.snapshot();
    added.validate().unwrap();
    let err = session.execute(APPLY_LOCAL_FOOTPRINT, &json!({"part_instance":first,"item":added,"expected_revision":rev})).unwrap_err();
    assert!(matches!(&err, CommandError::InvalidParams(msg) if msg.contains("preserve exact pad identities")), "{err:?}");

    // Removed pad refused.
    let mut removed = base_draft.clone();
    let pad_key = removed.objects.iter().find_map(|(k, p)| matches!(p, Primitive::Pad { pad } if pad.number == "2").then_some(*k)).unwrap();
    removed.objects.remove(&pad_key);
    let err = session.execute(APPLY_LOCAL_FOOTPRINT, &json!({"part_instance":first,"item":removed,"expected_revision":rev})).unwrap_err();
    assert!(matches!(&err, CommandError::InvalidParams(msg) if msg.contains("preserve exact pad identities")), "{err:?}");

    // Renumbered pad refused.
    let mut renumbered = base_draft.clone();
    for primitive in renumbered.objects.values_mut() {
        if let Primitive::Pad { pad } = primitive
            && pad.number == "2"
        {
            pad.number = "3".into();
        }
    }
    let err = session.execute(APPLY_LOCAL_FOOTPRINT, &json!({"part_instance":first,"item":renumbered,"expected_revision":rev})).unwrap_err();
    assert!(matches!(&err, CommandError::InvalidParams(msg) if msg.contains("preserve exact pad identities")), "{err:?}");

    // Symbol authoring item refused.
    let symbol = Draft::new(DraftKind::Symbol).unwrap();
    let err = session.execute(APPLY_LOCAL_FOOTPRINT, &json!({"part_instance":first,"item":symbol,"expected_revision":rev})).unwrap_err();
    assert!(matches!(&err, CommandError::InvalidParams(msg) if msg.contains("only to footprint items")), "{err:?}");

    // Stale revision refused.
    let err = session.execute(APPLY_LOCAL_FOOTPRINT, &json!({"part_instance":first,"item":base_draft,"expected_revision":rev + 1})).unwrap_err();
    assert!(matches!(err, CommandError::StaleRevision { current } if current == rev), "{err:?}");
    assert_eq!(session.revision(), rev);
}

/// Symbol-only instances receive a local footprint without deriving a native part, roundtrip offline, and undo cleanly.
#[test]
fn symbol_only_instance_local_footprint_applies_and_undoes() {
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    session.apply(PLACE_RESISTOR, &json!({"x_nm":0,"y_nm":0,"expected_revision":session.revision()})).unwrap();
    let id = session.project().unwrap().components().next().unwrap().id();
    session
        .apply(
            ASSIGN_FOOTPRINT,
            &json!({
                "component": id,
                "library": "basic-components",
                "definition": "resistor-0603",
                "definition_revision": 4,
                "mapping": {"1": "1", "2": "2"},
                "expected_revision": session.revision(),
            }),
        )
        .unwrap();
    session.apply(PLACE_ASSIGNED_FOOTPRINT, &json!({"component":id,"x_nm":0,"y_nm":0,"expected_revision":session.revision()})).unwrap();
    let before_bytes = encode_documents(session.snapshot().unwrap()).unwrap();
    let draft = forked_widened_footprint(&session, &id, 250_000);
    let applied = session.execute(APPLY_LOCAL_FOOTPRINT, &json!({"part_instance":id,"item":draft,"expected_revision":session.revision()})).unwrap();
    assert_eq!(applied["applied"], true);
    assert!(applied["origin_part"].is_null());
    assert!(applied["local_part"].is_null());
    assert!(applied["package"].is_null());
    assert!(applied["delta"].is_object());
    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    assert_eq!(encode_documents(decode_documents(&saved).unwrap()).unwrap(), saved);
    session.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before_bytes);
}
