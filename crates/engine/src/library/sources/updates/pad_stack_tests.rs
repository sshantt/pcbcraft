//! Comprehensive tests for reviewed bulk updates of named pad-stack template users.
use crate::{
    Session, SessionScope,
    board::{
        assignment::ASSIGN_FOOTPRINT,
        padstack::{SET_PAD_PROPERTIES, copper_order},
        track::{ADD_TRACKS, tests::view},
    },
    error_codes::ErrorCode,
    library::{
        parts::{PadStackTemplate, PartDefinition, Reference},
        sources::{
            APPLY_PAD_STACK_UPDATE, Documents, Key, Kind, LOAD, PREVIEW_PAD_STACK_UPDATE, REMOVE, WHERE_USED,
            inventory::Inventory, manufacturer_digest, part_digest,
        },
    },
    persistence::{decode_documents, encode_documents},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

/// Build a native library containing `c200h120` r1 (1.20 mm drill) and optional r2 (1.25 mm drill)
/// / r3 (1.30 mm drill, smaller 1.60 mm land), two footprints referencing `c200h120` r1
/// (`header-1x02` and `terminal-1x02`), a mixed footprint (`mixed-1x02` with pad 1 linked and
/// pad 2 unlinked with identical geometry), and a local-only footprint (`local-only-1x02` with
/// identical geometry and no template links).
fn pad_stack_update_documents(include_r2: bool, include_r3: bool) -> Documents {
    let manifest = json!({
        "format": "pcbcraft-library/1",
        "id": "padstack-demo",
        "name": "Pad-Stack Demo",
        "license": "MIT OR Apache-2.0"
    });
    let pad_stack_doc = |revision: u32, name: &str, width_nm: i64, drill_nm: i64| {
        json!({
            "format": "pcbcraft-pad-stack/1",
            "library": "padstack-demo",
            "id": "c200h120",
            "revision": revision,
            "name": name,
            "license": "MIT OR Apache-2.0",
            "source": {
                "kind": "original",
                "reference": "padstack-demo",
                "locator": format!("pad-stacks/c200h120.r{revision}.json")
            },
            "width_nm": width_nm,
            "height_nm": width_nm,
            "shape": "circle",
            "copper": "all_copper",
            "drill_nm": drill_nm
        })
    };
    let linked_pad = |number: &str, x_nm: i64| {
        json!({
            "number": number,
            "center": {"x_nm": x_nm, "y_nm": 0},
            "width_nm": 2_000_000,
            "height_nm": 2_000_000,
            "rotation": 0,
            "shape": "circle",
            "copper": "all_copper",
            "drill_nm": 1_200_000,
            "pad_stack_template": {"library": "padstack-demo", "id": "c200h120", "revision": 1}
        })
    };
    let unlinked_matching_pad = |number: &str, x_nm: i64| {
        json!({
            "number": number,
            "center": {"x_nm": x_nm, "y_nm": 0},
            "width_nm": 2_000_000,
            "height_nm": 2_000_000,
            "rotation": 0,
            "shape": "circle",
            "copper": "all_copper",
            "drill_nm": 1_200_000
        })
    };
    let footprint_doc = |id: &str, name: &str, format: &str, pads: Value| {
        json!({
            "format": format,
            "library": "padstack-demo",
            "id": id,
            "revision": 1,
            "name": name,
            "license": "MIT OR Apache-2.0",
            "source": {
                "kind": "original",
                "reference": "padstack-demo",
                "locator": format!("footprints/{id}.r1.json")
            },
            "pads": pads,
            "graphics": [
                {
                    "purpose": "fabrication",
                    "center": {"x_nm": 1_270_000, "y_nm": 0},
                    "width_nm": 5_000_000,
                    "height_nm": 2_400_000,
                    "rotation": 0
                }
            ]
        })
    };
    let mut docs = BTreeMap::from([
        ("library.json".into(), format!("{}\n", serde_json::to_string_pretty(&manifest).unwrap())),
        (
            "pad-stacks/c200h120.r1.json".into(),
            format!("{}\n", serde_json::to_string_pretty(&pad_stack_doc(1, "Circular 2.00 mm / 1.20 mm drill", 2_000_000, 1_200_000)).unwrap()),
        ),
        (
            "footprints/header-1x02.r1.json".into(),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&footprint_doc(
                    "header-1x02",
                    "Header 1x02",
                    "pcbcraft-footprint/22",
                    json!([linked_pad("1", 0), linked_pad("2", 2_540_000)])
                ))
                .unwrap()
            ),
        ),
        (
            "footprints/terminal-1x02.r1.json".into(),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&footprint_doc(
                    "terminal-1x02",
                    "Terminal 1x02",
                    "pcbcraft-footprint/22",
                    json!([linked_pad("1", 0), linked_pad("2", 5_000_000)])
                ))
                .unwrap()
            ),
        ),
        (
            "footprints/mixed-1x02.r1.json".into(),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&footprint_doc(
                    "mixed-1x02",
                    "Mixed 1x02",
                    "pcbcraft-footprint/22",
                    json!([linked_pad("1", 0), unlinked_matching_pad("2", 2_540_000)])
                ))
                .unwrap()
            ),
        ),
        (
            "footprints/local-only-1x02.r1.json".into(),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&footprint_doc(
                    "local-only-1x02",
                    "Local-only 1x02",
                    "pcbcraft-footprint/7",
                    json!([unlinked_matching_pad("1", 0), unlinked_matching_pad("2", 2_540_000)])
                ))
                .unwrap()
            ),
        ),
    ]);
    if include_r2 {
        docs.insert(
            "pad-stacks/c200h120.r2.json".into(),
            format!("{}\n", serde_json::to_string_pretty(&pad_stack_doc(2, "Circular 2.00 mm / 1.25 mm drill", 2_000_000, 1_250_000)).unwrap()),
        );
    }
    if include_r3 {
        docs.insert(
            "pad-stacks/c200h120.r3.json".into(),
            format!("{}\n", serde_json::to_string_pretty(&pad_stack_doc(3, "Circular 1.60 mm / 1.30 mm drill", 1_600_000, 1_300_000)).unwrap()),
        );
    }
    docs
}

fn new_board_project_with_resistors(count: usize) -> (Session, Vec<String>) {
    let mut session = Session::default();
    session.apply("project.new", &json!({"name": "Pad-Stack Bulk Update", "create_board": true})).unwrap();
    let rev = session.revision();
    session.apply(crate::INITIALIZE_BOARD_SETUP, &json!({"copper_layers": 2, "expected_revision": rev})).unwrap();
    for i in 0..count {
        let rev = session.revision();
        session.apply(crate::PLACE_RESISTOR, &json!({"x_nm": i as i64 * 20_000_000, "y_nm": 0, "expected_revision": rev})).unwrap();
    }
    let ids: Vec<String> = session.project().unwrap().components().map(|c| c.id()).collect();
    (session, ids)
}

fn assign_and_place(session: &mut Session, component: &str, definition: &str, x_nm: i64, y_nm: i64) {
    let rev = session.revision();
    session
        .apply(
            ASSIGN_FOOTPRINT,
            &json!({
                "component": component,
                "library": "padstack-demo",
                "definition": definition,
                "definition_revision": 1,
                "mapping": {"1": "1", "2": "2"},
                "expected_revision": rev
            }),
        )
        .unwrap();
    let rev = session.revision();
    session
        .apply(crate::PLACE_ASSIGNED_FOOTPRINT, &json!({"component": component, "x_nm": x_nm, "y_nm": y_nm, "expected_revision": rev}))
        .unwrap();
}

/// Core end-to-end test: update `c200h120` from 1.20 mm drill (r1) to 1.25 mm drill (r2) across
/// two placed footprints (`header-1x02` and `terminal-1x02`), verify single-step Undo/Redo,
/// verify old template is pruned, verify offline reopen after removing external library source,
/// and verify chained r2 -> r3 update works seamlessly.
#[test]
fn update_c200h120_across_two_footprints_with_single_undo_and_offline_reopen() {
    let (mut session, components) = new_board_project_with_resistors(2);
    session.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, true)})).unwrap();
    assign_and_place(&mut session, &components[0], "header-1x02", 10_000_000, 10_000_000);
    assign_and_place(&mut session, &components[1], "terminal-1x02", 30_000_000, 10_000_000);

    let before_bytes = encode_documents(session.snapshot().unwrap()).unwrap();
    let rev_before = session.revision();
    let undo_before = session.undo.len();

    // Preview targeting explicit r2 (1.25 mm drill).
    let preview_params = json!({
        "library": "padstack-demo",
        "definition": "c200h120",
        "definition_revision": 1,
        "target_revision": 2,
        "expected_revision": rev_before
    });
    let preview = session.execute(PREVIEW_PAD_STACK_UPDATE, &preview_params).unwrap();
    assert_eq!(preview["applied"], false);
    assert_eq!(preview["updated_count"], 2);
    assert_eq!(preview["updated_pad_count"], 4);
    assert_eq!(preview["skipped_locked_count"], 0);
    assert_eq!(preview["skipped_local_only_count"], 0);
    assert_eq!(preview["template_changes"], json!(["drill"]));
    assert_eq!(preview["from"]["revision"], 1);
    assert_eq!(preview["to"]["revision"], 2);
    assert!(preview["preview"].as_str().is_some_and(|s| s.len() == 64));
    // Preview must not mutate project state or Undo history.
    assert_eq!(session.revision(), rev_before);
    assert_eq!(session.undo.len(), undo_before);

    // Apply with confirmation digest.
    let mut apply_params = preview_params.clone();
    apply_params["preview"] = preview["preview"].clone();
    let applied = session.execute(APPLY_PAD_STACK_UPDATE, &apply_params).unwrap();
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["updated_count"], 2);
    assert_eq!(applied["updated_pad_count"], 4);
    assert_eq!(session.revision(), rev_before + 1);
    assert_eq!(session.undo.len(), undo_before + 1);

    // Every pad on both footprints now has 1.25 mm drill and points to c200h120 r2.
    let expected_r2 = Reference { library: "padstack-demo".into(), id: "c200h120".into(), revision: 2 };
    for fp in view(&session).footprints() {
        for pad_no in ["1", "2"] {
            let props = view(&session).pad_properties(&fp.id, pad_no).unwrap();
            assert_eq!(props.effective.drill_nm, Some(1_250_000));
            assert_eq!(props.effective.pad_stack_template.as_ref(), Some(&expected_r2));
            assert!(!props.overridden);
        }
    }

    // Old template r1 is pruned; only r2 is written to library/pad-stacks/.
    let after_bytes = encode_documents(session.snapshot().unwrap()).unwrap();
    let ps_files: Vec<_> = after_bytes.keys().filter(|k| k.starts_with("library/pad-stacks/")).cloned().collect();
    assert_eq!(ps_files, vec!["library/pad-stacks/padstack-demo/c200h120.r2.json"]);

    // Inventory stays conflict-free (derived footprints are project-only; r2 matches source).
    let inv = Inventory::from_project(session.project().unwrap()).unwrap();
    for entry in inv.entries() {
        assert_ne!(inv.status(&entry.item, session.libraries()), "Conflict", "conflict on {:?}", entry.item.key);
    }

    // where_used finds both footprints under r2 and none under r1.
    let wu_r2 = session
        .execute(WHERE_USED, &json!({"library": "padstack-demo", "kind": "pad_stack", "definition": "c200h120", "definition_revision": 2}))
        .unwrap();
    assert_eq!(wu_r2["instances"].as_array().unwrap().len(), 2);
    let wu_r1 = session
        .execute(WHERE_USED, &json!({"library": "padstack-demo", "kind": "pad_stack", "definition": "c200h120", "definition_revision": 1}))
        .unwrap();
    assert_eq!(wu_r1["instances"].as_array().unwrap().len(), 0);

    // Remove the external library source and reopen offline: both footprints remain at 1.25 mm.
    let mut offline = Session::default();
    let reopened = decode_documents(&after_bytes).unwrap();
    offline.open_snapshot(reopened);
    for fp in view(&offline).footprints() {
        for pad_no in ["1", "2"] {
            assert_eq!(view(&offline).pad_properties(&fp.id, pad_no).unwrap().effective.drill_nm, Some(1_250_000));
        }
    }
    assert_eq!(encode_documents(offline.snapshot().unwrap()).unwrap(), after_bytes);

    // Chained update r2 -> r3 (omitting target_revision selects latest r3 automatically).
    let preview_r3 = session
        .execute(
            PREVIEW_PAD_STACK_UPDATE,
            &json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 2, "expected_revision": session.revision()}),
        )
        .unwrap();
    assert_eq!(preview_r3["to"]["revision"], 3);
    assert_eq!(preview_r3["updated_count"], 2);
    assert_eq!(preview_r3["template_changes"], json!(["resized", "drill"]));
    session
        .execute(
            APPLY_PAD_STACK_UPDATE,
            &json!({
                "library": "padstack-demo",
                "definition": "c200h120",
                "definition_revision": 2,
                "expected_revision": session.revision(),
                "preview": preview_r3["preview"]
            }),
        )
        .unwrap();
    for fp in view(&session).footprints() {
        assert_eq!(view(&session).pad_properties(&fp.id, "1").unwrap().effective.drill_nm, Some(1_300_000));
    }

    // Undo r2->r3, then Undo r1->r2 in one step each: restores exact pre-update bytes!
    session.apply("edit.undo", &Value::Null).unwrap();
    for fp in view(&session).footprints() {
        assert_eq!(view(&session).pad_properties(&fp.id, "1").unwrap().effective.drill_nm, Some(1_250_000));
    }
    session.apply("edit.undo", &Value::Null).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before_bytes);

    // Redo restores r2 cleanly.
    session.apply("edit.redo", &Value::Null).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), after_bytes);
}

/// Local copies — both board-local `pad_overrides` AND footprint-level unlinked pads with
/// geometry identical to the old template — must remain untouched and must NEVER be auto-relinked.
#[test]
fn local_copies_stay_untouched_and_are_never_auto_relinked() {
    let (mut session, components) = new_board_project_with_resistors(3);
    session.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, false)})).unwrap();
    // Component 0: header-1x02 (both pads linked; we will detach pad 2 on the board via set_pad_properties).
    assign_and_place(&mut session, &components[0], "header-1x02", 10_000_000, 10_000_000);
    // Component 1: mixed-1x02 (pad 1 linked to c200h120 r1; pad 2 unlinked with identical 1.20 mm geometry).
    assign_and_place(&mut session, &components[1], "mixed-1x02", 30_000_000, 10_000_000);
    // Component 2: local-only-1x02 (both pads unlinked with identical 1.20 mm geometry).
    assign_and_place(&mut session, &components[2], "local-only-1x02", 50_000_000, 10_000_000);

    // Detach pad 2 of footprint-1 on the board (local override keeping 1.20 mm drill, template: None).
    let fp_ids: Vec<String> = view(&session).footprints().map(|f| f.id).collect();
    let mut local_pad2 = view(&session).pad_properties(&fp_ids[0], "2").unwrap().default.clone();
    local_pad2.pad_stack_template = None;
    let rev = session.revision();
    session
        .apply(
            SET_PAD_PROPERTIES,
            &json!({"footprint": fp_ids[0], "pad": "2", "properties": local_pad2, "expected_revision": rev}),
        )
        .unwrap();

    let params = json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": session.revision()});
    let preview = session.execute(PREVIEW_PAD_STACK_UPDATE, &params).unwrap();
    // Only components 0 and 1 reference c200h120 r1; component 2 (local-only-1x02) is NOT listed!
    assert_eq!(preview["updated_count"], 2);
    assert_eq!(preview["updated_pad_count"], 2); // pad 1 on fp 0, pad 1 on fp 1
    let users = preview["users"].as_array().unwrap();
    assert_eq!(users[0]["updated_pads"], json!(["1"]));
    assert_eq!(users[0]["local_pads_unchanged"], json!(["2"]));
    assert_eq!(users[1]["updated_pads"], json!(["1"]));
    assert_eq!(users[1]["local_pads_unchanged"], json!([]));

    let mut apply_params = params;
    apply_params["preview"] = preview["preview"].clone();
    session.execute(APPLY_PAD_STACK_UPDATE, &apply_params).unwrap();

    // Footprint 0: pad 1 updated to 1.25 mm (linked r2); pad 2 STILL local override at 1.20 mm (template: None).
    let fp0_p1 = view(&session).pad_properties(&fp_ids[0], "1").unwrap();
    let fp0_p2 = view(&session).pad_properties(&fp_ids[0], "2").unwrap();
    assert_eq!(fp0_p1.effective.drill_nm, Some(1_250_000));
    assert_eq!(fp0_p1.effective.pad_stack_template.as_ref().map(|r| r.revision), Some(2));
    assert!(!fp0_p1.overridden);
    assert_eq!(fp0_p2.effective.drill_nm, Some(1_200_000));
    assert_eq!(fp0_p2.effective.pad_stack_template, None);
    assert!(fp0_p2.overridden);

    // Footprint 1 (mixed-1x02): pad 1 updated to 1.25 mm (linked r2); pad 2 STILL unlinked at 1.20 mm.
    let fp1_p1 = view(&session).pad_properties(&fp_ids[1], "1").unwrap();
    let fp1_p2 = view(&session).pad_properties(&fp_ids[1], "2").unwrap();
    assert_eq!(fp1_p1.effective.drill_nm, Some(1_250_000));
    assert_eq!(fp1_p1.effective.pad_stack_template.as_ref().map(|r| r.revision), Some(2));
    assert_eq!(fp1_p2.effective.drill_nm, Some(1_200_000));
    assert_eq!(fp1_p2.effective.pad_stack_template, None);

    // Footprint 2 (local-only-1x02): untouched at 1.20 mm and still padstack-demo/local-only-1x02 r1.
    let fp2_p1 = view(&session).pad_properties(&fp_ids[2], "1").unwrap();
    assert_eq!(fp2_p1.effective.drill_nm, Some(1_200_000));
    assert_eq!(fp2_p1.effective.pad_stack_template, None);
    assert_eq!(session.project().unwrap().board.footprints()[2].library.as_deref(), Some("padstack-demo"));

    // Save + reopen offline succeeds with board override preserved.
    let docs = encode_documents(session.snapshot().unwrap()).unwrap();
    let reopened = decode_documents(&docs).unwrap();
    let mut offline = Session::default();
    offline.open_snapshot(reopened);
    let reopened_p2 = view(&offline).pad_properties(&fp_ids[0], "2").unwrap();
    assert!(reopened_p2.overridden);
    assert_eq!(reopened_p2.effective.drill_nm, Some(1_200_000));
    assert_eq!(reopened_p2.effective.pad_stack_template, None);
}

/// Locked footprints are skipped by default (`include_locked: false`) and updated when
/// `include_locked: true` is explicitly passed. When all users are locked, preview reports
/// `preview: null` and apply refuses cleanly without mutating state.
#[test]
fn locked_footprints_are_skipped_by_default_and_updated_with_include_locked() {
    let (mut session, components) = new_board_project_with_resistors(2);
    session.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, false)})).unwrap();
    assign_and_place(&mut session, &components[0], "header-1x02", 10_000_000, 10_000_000);
    assign_and_place(&mut session, &components[1], "header-1x02", 30_000_000, 10_000_000);

    // Lock the second footprint.
    let fp_ids: Vec<String> = view(&session).footprints().map(|f| f.id).collect();
    let rev = session.revision();
    session
        .apply(crate::SET_FOOTPRINT_TRANSFORM, &json!({"footprint": fp_ids[1], "locked": true, "expected_revision": rev}))
        .unwrap();

    // Default preview skips locked footprint 1, updates unlocked footprint 0.
    let params = json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": session.revision()});
    let preview = session.execute(PREVIEW_PAD_STACK_UPDATE, &params).unwrap();
    assert_eq!(preview["updated_count"], 1);
    assert_eq!(preview["skipped_locked_count"], 1);
    let users = preview["users"].as_array().unwrap();
    assert_eq!(users[0]["status"], "update");
    assert_eq!(users[1]["status"], "skipped_locked");

    // Apply updates only footprint 0; footprint 1 remains on r1 (1.20 mm), and BOTH r1 & r2 stay pinned.
    let mut apply_params = params;
    apply_params["preview"] = preview["preview"].clone();
    session.execute(APPLY_PAD_STACK_UPDATE, &apply_params).unwrap();
    assert_eq!(view(&session).pad_properties(&fp_ids[0], "1").unwrap().effective.drill_nm, Some(1_250_000));
    assert_eq!(view(&session).pad_properties(&fp_ids[1], "1").unwrap().effective.drill_nm, Some(1_200_000));
    let docs = encode_documents(session.snapshot().unwrap()).unwrap();
    assert!(docs.contains_key("library/pad-stacks/padstack-demo/c200h120.r1.json"));
    assert!(docs.contains_key("library/pad-stacks/padstack-demo/c200h120.r2.json"));
    decode_documents(&docs).unwrap();

    // Now ONLY the locked footprint remains on r1: preview with include_locked: false returns
    // updated_count: 0, preview: null, and apply refuses cleanly.
    let locked_only_params =
        json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": session.revision()});
    let skipped_preview = session.execute(PREVIEW_PAD_STACK_UPDATE, &locked_only_params).unwrap();
    assert_eq!(skipped_preview["updated_count"], 0);
    assert_eq!(skipped_preview["skipped_locked_count"], 1);
    assert_eq!(skipped_preview["preview"], Value::Null);
    let mut dummy_apply = locked_only_params;
    dummy_apply["preview"] = json!("0".repeat(64));
    let err = session.execute(APPLY_PAD_STACK_UPDATE, &dummy_apply).unwrap_err();
    assert_eq!(err.code(), ErrorCode::InvalidParams);
    assert!(err.to_string().contains("include_locked"));

    // Preview + apply with include_locked: true updates the locked footprint too and prunes r1!
    let force_params = json!({
        "library": "padstack-demo",
        "definition": "c200h120",
        "definition_revision": 1,
        "include_locked": true,
        "expected_revision": session.revision()
    });
    let force_preview = session.execute(PREVIEW_PAD_STACK_UPDATE, &force_params).unwrap();
    assert_eq!(force_preview["updated_count"], 1);
    assert_eq!(force_preview["skipped_locked_count"], 0);
    let mut force_apply = force_params;
    force_apply["preview"] = force_preview["preview"].clone();
    session.execute(APPLY_PAD_STACK_UPDATE, &force_apply).unwrap();
    assert_eq!(view(&session).pad_properties(&fp_ids[1], "1").unwrap().effective.drill_nm, Some(1_250_000));
    let docs_after = encode_documents(session.snapshot().unwrap()).unwrap();
    assert!(!docs_after.contains_key("library/pad-stacks/padstack-demo/c200h120.r1.json"));
    assert!(docs_after.contains_key("library/pad-stacks/padstack-demo/c200h120.r2.json"));
}

/// Shrinking a template's copper land reports lost straight-track contact in `loose_ends` while
/// leaving the track in place on apply.
#[test]
fn shrinking_template_reports_loose_ends_and_keeps_copper_in_place() {
    let (mut session, components) = new_board_project_with_resistors(1);
    session.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, true)})).unwrap();
    assign_and_place(&mut session, &components[0], "header-1x02", 10_000_000, 10_000_000);
    let front_layer = copper_order(session.project().unwrap().board.setup.as_ref().unwrap())[0];
    // Pad 1 center is (10.0 mm, 10.0 mm), radius 1.00 mm (r1) -> 0.80 mm (r3).
    // Place a 0.20 mm wide track starting at (10.95 mm, 10.0 mm): overlaps r1 (dist 0.95 <= 1.0 + 0.10),
    // loses contact at r3 (dist 0.95 > 0.80 + 0.10 => 0.05 mm gap).
    let rev = session.revision();
    session
        .apply(
            ADD_TRACKS,
            &json!({
                "layer": front_layer,
                "width_nm": 200_000,
                "points": [{"x_nm": 10_950_000, "y_nm": 10_000_000}, {"x_nm": 15_000_000, "y_nm": 10_000_000}],
                "expected_revision": rev
            }),
        )
        .unwrap();

    let preview = session
        .execute(
            PREVIEW_PAD_STACK_UPDATE,
            &json!({
                "library": "padstack-demo",
                "definition": "c200h120",
                "definition_revision": 1,
                "target_revision": 3,
                "expected_revision": session.revision()
            }),
        )
        .unwrap();
    assert_eq!(preview["loose_end_count"], 1);
    let pad1 = &preview["users"][0]["pads"][0];
    assert_eq!(pad1["number"], "1");
    assert_eq!(pad1["loose_ends"].as_array().unwrap().len(), 1);
    assert_eq!(pad1["loose_ends"][0]["kind"], "track_start");
    assert!(pad1["loose_ends"][0]["gap_nm"].as_f64().unwrap() > 0.0);

    // Apply keeps the track untouched in place.
    let tracks_before = session.project().unwrap().board.tracks.clone();
    session
        .execute(
            APPLY_PAD_STACK_UPDATE,
            &json!({
                "library": "padstack-demo",
                "definition": "c200h120",
                "definition_revision": 1,
                "target_revision": 3,
                "expected_revision": session.revision(),
                "preview": preview["preview"]
            }),
        )
        .unwrap();
    assert_eq!(session.project().unwrap().board.tracks, tracks_before);
}

/// Stale previews, stale revisions, catalog changes, non-newer targets, unpinned templates,
/// read-only sessions and conflicting target templates are all refused cleanly without mutating
/// project state or history.
#[test]
fn guards_refuse_stale_preview_catalog_change_bad_target_and_read_only_apply() {
    let (mut session, components) = new_board_project_with_resistors(1);
    session.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, false)})).unwrap();
    assign_and_place(&mut session, &components[0], "header-1x02", 10_000_000, 10_000_000);

    let rev = session.revision();
    let base_params = json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": rev});
    let preview = session.execute(PREVIEW_PAD_STACK_UPDATE, &base_params).unwrap();

    // 1. Stale revision -> StaleRevision.
    let mut stale_rev = base_params.clone();
    stale_rev["expected_revision"] = json!(rev.saturating_sub(1));
    assert_eq!(session.execute(PREVIEW_PAD_STACK_UPDATE, &stale_rev).unwrap_err().code(), ErrorCode::StaleRevision);

    // 2. Non-newer target_revision -> InvalidParams.
    let mut non_newer = base_params.clone();
    non_newer["target_revision"] = json!(1);
    assert_eq!(session.execute(PREVIEW_PAD_STACK_UPDATE, &non_newer).unwrap_err().code(), ErrorCode::InvalidParams);

    // 3. Unpinned template -> InvalidParams.
    let unpinned = json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 2, "expected_revision": rev});
    assert_eq!(session.execute(PREVIEW_PAD_STACK_UPDATE, &unpinned).unwrap_err().code(), ErrorCode::InvalidParams);

    // 4. Wrong preview digest -> InvalidParams.
    let mut wrong_digest = base_params.clone();
    wrong_digest["preview"] = json!("a".repeat(64));
    assert_eq!(session.execute(APPLY_PAD_STACK_UPDATE, &wrong_digest).unwrap_err().code(), ErrorCode::InvalidParams);

    // 5. Changing include_locked after previewing invalidates the digest.
    let mut changed_flag = base_params.clone();
    changed_flag["include_locked"] = json!(true);
    changed_flag["preview"] = preview["preview"].clone();
    assert_eq!(session.execute(APPLY_PAD_STACK_UPDATE, &changed_flag).unwrap_err().code(), ErrorCode::InvalidParams);

    // 6. Reloading catalog bumps catalog_generation and invalidates the preview digest!
    let mut reloaded = Session::default();
    reloaded.open_snapshot(session.snapshot().unwrap());
    reloaded.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, false)})).unwrap();
    let reload_preview = reloaded
        .execute(
            PREVIEW_PAD_STACK_UPDATE,
            &json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": reloaded.revision()}),
        )
        .unwrap();
    reloaded.execute(REMOVE, &json!({"source": "padstack-demo"})).unwrap();
    reloaded.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, false)})).unwrap();
    assert_eq!(
        reloaded
            .execute(
                APPLY_PAD_STACK_UPDATE,
                &json!({
                    "library": "padstack-demo",
                    "definition": "c200h120",
                    "definition_revision": 1,
                    "expected_revision": reloaded.revision(),
                    "preview": reload_preview["preview"]
                }),
            )
            .unwrap_err()
            .code(),
        ErrorCode::InvalidParams
    );

    // 7. Conflicting second library source at target r2 refuses cleanly.
    let mut conflict_docs = pad_stack_update_documents(true, false);
    let r2 = conflict_docs.get_mut("pad-stacks/c200h120.r2.json").unwrap();
    *r2 = r2.replace("1250000", "1260000");
    let mut conflicting = Session::default();
    conflicting.open_snapshot(session.snapshot().unwrap());
    conflicting.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, false)})).unwrap();
    conflicting.execute(LOAD, &json!({"source": "padstack-conflict", "documents": conflict_docs})).unwrap();
    assert_eq!(
        conflicting
            .execute(
                PREVIEW_PAD_STACK_UPDATE,
                &json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": conflicting.revision()}),
            )
            .unwrap_err()
            .code(),
        ErrorCode::InvalidParams
    );

    // 8. Read-only session allows preview and refuses apply with OutOfScope.
    let mut reader = Session::with_scope(SessionScope::ReadOnly);
    reader.open_snapshot(session.snapshot().unwrap());
    reader.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, false)})).unwrap();
    let ro_params = json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": reader.revision()});
    let ro_preview = reader.execute(PREVIEW_PAD_STACK_UPDATE, &ro_params).unwrap();
    assert_eq!(ro_preview["updated_count"], 1);
    let mut ro_apply = ro_params;
    ro_apply["preview"] = ro_preview["preview"].clone();
    assert_eq!(reader.execute(APPLY_PAD_STACK_UPDATE, &ro_apply).unwrap_err().code(), ErrorCode::OutOfScope);
}

/// Schematic-only projects (no board yet) with unplaced footprint assignments update cleanly,
/// prune the old template, and round-trip through save/reopen.
#[test]
fn schematic_only_unplaced_assignments_update_and_reopen_cleanly() {
    let mut session = Session::default();
    session.apply("project.new", &json!({"name": "Schematic Only Pad-Stack", "create_board": false})).unwrap();
    session.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, false)})).unwrap();
    let rev = session.revision();
    session.apply(crate::PLACE_RESISTOR, &json!({"x_nm": 0, "y_nm": 0, "expected_revision": rev})).unwrap();
    let comp = session.project().unwrap().components().next().unwrap().id();
    let rev = session.revision();
    session
        .apply(
            ASSIGN_FOOTPRINT,
            &json!({
                "component": comp,
                "library": "padstack-demo",
                "definition": "header-1x02",
                "definition_revision": 1,
                "mapping": {"1": "1", "2": "2"},
                "expected_revision": rev
            }),
        )
        .unwrap();

    let params = json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": session.revision()});
    let preview = session.execute(PREVIEW_PAD_STACK_UPDATE, &params).unwrap();
    assert_eq!(preview["updated_count"], 1);
    assert_eq!(preview["users"][0]["placed"], false);
    assert_eq!(preview["users"][0]["footprint"], Value::Null);
    assert_eq!(preview["users"][0]["loose_ends"], Value::Null); // loose_ends is inside pads[]
    assert_eq!(preview["users"][0]["pads"][0]["after_drill_nm"], 1_250_000);

    let mut apply = params;
    apply["preview"] = preview["preview"].clone();
    session.execute(APPLY_PAD_STACK_UPDATE, &apply).unwrap();

    let docs = encode_documents(session.snapshot().unwrap()).unwrap();
    assert!(!docs.contains_key("library/pad-stacks/padstack-demo/c200h120.r1.json"));
    assert!(docs.contains_key("library/pad-stacks/padstack-demo/c200h120.r2.json"));
    let reopened = decode_documents(&docs).unwrap();
    assert_eq!(encode_documents(reopened).unwrap(), docs);
}

/// Board-only footprints (with no schematic component) and accepted board baselines both stay
/// valid and consistent through update, save and offline reopen.
#[test]
fn board_only_and_baseline_placements_stay_consistent() {
    let (mut session, components) = new_board_project_with_resistors(2);
    session.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, false)})).unwrap();
    assign_and_place(&mut session, &components[0], "header-1x02", 10_000_000, 10_000_000);
    assign_and_place(&mut session, &components[1], "terminal-1x02", 30_000_000, 10_000_000);

    // Initialize accepted board baseline for component 0, and convert the second placement into a
    // board-only mechanical placement (`board_reference = Some("H1")`, no schematic owner).
    let mut snap = (*session.snapshot().unwrap()).clone();
    {
        let comp1_ordinal = snap.board.footprints().last().unwrap().component;
        let board = Arc::make_mut(&mut snap.board);
        board.assignments.remove(&comp1_ordinal);
        let fp = board.footprints_mut().last_mut().unwrap();
        fp.component = 0;
        fp.board_reference = Some("H1".into());
        fp.mapping = Some(BTreeMap::new());
    }
    session.open_snapshot(Arc::new(snap));
    session.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, false)})).unwrap();
    let rev = session.revision();
    session.apply(crate::INITIALIZE_UPDATE_BASELINE, &json!({"expected_revision": rev})).unwrap();
    assert!(session.project().unwrap().board.baseline.is_some());

    let params = json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": session.revision()});
    let preview = session.execute(PREVIEW_PAD_STACK_UPDATE, &params).unwrap();
    assert_eq!(preview["updated_count"], 2);
    assert_eq!(preview["users"][0]["board_only"], false);
    assert_eq!(preview["users"][1]["board_only"], true);
    assert_eq!(preview["users"][1]["reference"], "H1");
    assert_eq!(preview["users"][1]["part_instance"], Value::Null);

    let mut apply = params;
    apply["preview"] = preview["preview"].clone();
    session.execute(APPLY_PAD_STACK_UPDATE, &apply).unwrap();

    // Baseline still validates cleanly and matches the updated placement, and board-only placement
    // updated to c200h120 r2 and round-trips through save/reopen.
    let snapshot = session.snapshot().unwrap();
    let baseline = snapshot.board.baseline.as_ref().unwrap();
    baseline.validate().unwrap();
    baseline.validate_assets(&snapshot).unwrap();
    baseline.validate_footprint(&snapshot.board.footprints()[0]).unwrap();
    assert_eq!(snapshot.board.footprints()[1].board_reference.as_deref(), Some("H1"));
    let fp_id = format!("footprint-{}", snapshot.board.footprints()[1].id);
    assert_eq!(view(&session).pad_properties(&fp_id, "1").unwrap().effective.drill_nm, Some(1_250_000));
    let docs = encode_documents(snapshot).unwrap();
    assert!(!docs.contains_key("library/pad-stacks/padstack-demo/c200h120.r1.json"));
    assert!(docs.contains_key("library/pad-stacks/padstack-demo/c200h120.r2.json"));
    decode_documents(&docs).unwrap();
}

/// Native generic part whose package footprint references `c200h120` r1 updates cleanly via a
/// derived project-pad-stack part, while a manufacturer-bound selection is refused clearly.
#[test]
fn native_part_updates_without_mpn_and_refuses_with_bound_manufacturer() {
    let mut docs = pad_stack_update_documents(true, false);
    let manifest = docs["library.json"].clone();
    let symbol_prep = crate::authoring::publishing::prepare(
        Arc::new(crate::authoring::Item::new(crate::authoring::Kind::Symbol).unwrap()),
        &manifest,
        0,
        None,
        false,
    )
    .unwrap();
    let symbol = symbol_prep.item().symbol().unwrap();
    docs.extend(symbol_prep.documents().clone());

    let part = json!({
        "format": "pcbcraft-part/1",
        "library": "padstack-demo",
        "id": "demo-header",
        "revision": 1,
        "name": "Demo Header",
        "license": "MIT OR Apache-2.0",
        "source": {"kind": "original", "reference": "padstack-demo", "locator": "parts/demo-header.r1.json"},
        "symbol": {"library": "padstack-demo", "id": symbol.id, "revision": 1},
        "packages": {
            "hdr": {
                "name": "Header 1x02",
                "footprint": {"library": "padstack-demo", "id": "header-1x02", "revision": 1},
                "mapping": {"1": ["1"], "2": ["2"]}
            }
        }
    });
    let part_encoded = PartDefinition::read(&serde_json::to_string(&part).unwrap()).unwrap().encode().unwrap();
    docs.insert("parts/demo-header.r1.json".into(), part_encoded);

    let mpn = json!({
        "format": "pcbcraft-manufacturer-part/1",
        "library": "padstack-demo",
        "id": "demo-hdr-mpn",
        "revision": 1,
        "name": "Demo Header MPN",
        "license": "MIT OR Apache-2.0",
        "source": {"kind": "original", "reference": "padstack-demo", "locator": "manufacturer-parts/demo-hdr-mpn.r1.json"},
        "manufacturer": "Illustrative",
        "mpn": "DEMO-HDR-1X02",
        "part": {"library": "padstack-demo", "id": "demo-header", "revision": 1},
        "package": "hdr",
        "datasheet": "https://example.invalid/demo-hdr.pdf",
        "specifications": {}
    });
    docs.insert("manufacturer-parts/demo-hdr-mpn.r1.json".into(), format!("{}\n", serde_json::to_string_pretty(&mpn).unwrap()));

    // Case A: generic native part without a bound manufacturer selection updates cleanly.
    let mut session = Session::default();
    session.apply("project.new", &json!({"name": "Native Part Pad-Stack", "create_board": true})).unwrap();
    let rev = session.revision();
    session.apply(crate::INITIALIZE_BOARD_SETUP, &json!({"copper_layers": 2, "expected_revision": rev})).unwrap();
    let loaded = session.execute(LOAD, &json!({"source": "padstack-demo", "documents": docs})).unwrap();
    let entry = loaded.as_array().unwrap().iter().find(|s| s["source"] == "padstack-demo").unwrap();
    assert_eq!(entry["problems"], json!([]));

    let part_ref = Reference { library: "padstack-demo".into(), id: "demo-header".into(), revision: 1 };
    let digest = part_digest(session.libraries().resolve_part(&part_ref).unwrap());
    let rev = session.revision();
    session
        .apply(
            crate::part_instances::PLACE_PART,
            &json!({
                "library": "padstack-demo",
                "definition": "demo-header",
                "definition_revision": 1,
                "definition_digest": digest,
                "package": "hdr",
                "x_nm": 0,
                "y_nm": 0,
                "expected_revision": rev
            }),
        )
        .unwrap();
    let comp = session.project().unwrap().components().next().unwrap().id();
    let rev = session.revision();
    session
        .apply(crate::PLACE_ASSIGNED_FOOTPRINT, &json!({"component": comp, "x_nm": 10_000_000, "y_nm": 10_000_000, "expected_revision": rev}))
        .unwrap();

    // Preview + apply updates the native part to a project-pad-stack part and c200h120 r2.
    let params = json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": session.revision()});
    let preview = session.execute(PREVIEW_PAD_STACK_UPDATE, &params).unwrap();
    assert_eq!(preview["updated_count"], 1);
    let mut apply = params;
    apply["preview"] = preview["preview"].clone();
    session.execute(APPLY_PAD_STACK_UPDATE, &apply).unwrap();

    let fp_id = view(&session).footprints().next().unwrap().id;
    assert_eq!(view(&session).pad_properties(&fp_id, "1").unwrap().effective.drill_nm, Some(1_250_000));
    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    assert!(!saved.contains_key("library/pad-stacks/padstack-demo/c200h120.r1.json"));
    assert!(saved.contains_key("library/pad-stacks/padstack-demo/c200h120.r2.json"));
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(encode_documents(reopened).unwrap(), saved);

    // Case B: native part WITH a bound manufacturer selection refuses cleanly without mutating.
    let mut mpn_session = Session::default();
    mpn_session.apply("project.new", &json!({"name": "Native MPN Pad-Stack", "create_board": true})).unwrap();
    let rev = mpn_session.revision();
    mpn_session.apply(crate::INITIALIZE_BOARD_SETUP, &json!({"copper_layers": 2, "expected_revision": rev})).unwrap();
    mpn_session.execute(LOAD, &json!({"source": "padstack-demo", "documents": docs})).unwrap();
    let mpn_ref = Reference { library: "padstack-demo".into(), id: "demo-hdr-mpn".into(), revision: 1 };
    let mpn_part = mpn_session.libraries().manufacturer_part(&mpn_ref).unwrap();
    let mpn_dig = manufacturer_digest(&mpn_part);
    let rev = mpn_session.revision();
    mpn_session
        .apply(
            crate::part_instances::PLACE_PART,
            &json!({
                "library": "padstack-demo",
                "definition": "demo-header",
                "definition_revision": 1,
                "definition_digest": digest,
                "package": "hdr",
                "manufacturer": {"library": "padstack-demo", "id": "demo-hdr-mpn", "revision": 1},
                "manufacturer_digest": mpn_dig,
                "x_nm": 0,
                "y_nm": 0,
                "expected_revision": rev
            }),
        )
        .unwrap();
    let mpn_comp = mpn_session.project().unwrap().components().next().unwrap().id();
    let rev = mpn_session.revision();
    mpn_session
        .apply(crate::PLACE_ASSIGNED_FOOTPRINT, &json!({"component": mpn_comp, "x_nm": 10_000_000, "y_nm": 10_000_000, "expected_revision": rev}))
        .unwrap();
    let err = mpn_session
        .execute(
            PREVIEW_PAD_STACK_UPDATE,
            &json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": mpn_session.revision()}),
        )
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::InvalidParams);
    assert!(err.to_string().contains("manufacturer selection"));
    let _ = PadStackTemplate::key;
    let _ = Key { library: "padstack-demo".into(), kind: Kind::PadStack, id: "c200h120".into(), revision: 2 };
}

/// A placement whose template-linked pads were ALL overridden locally on the board is skipped as
/// `skipped_local_only`, left untouched, and refuses apply when no other eligible pads exist.
#[test]
fn fully_overridden_placement_is_skipped_local_only() {
    let (mut session, components) = new_board_project_with_resistors(1);
    session.execute(LOAD, &json!({"source": "padstack-demo", "documents": pad_stack_update_documents(true, false)})).unwrap();
    assign_and_place(&mut session, &components[0], "header-1x02", 10_000_000, 10_000_000);
    let fp_id = view(&session).footprints().next().unwrap().id;
    for pad_no in ["1", "2"] {
        let mut local = view(&session).pad_properties(&fp_id, pad_no).unwrap().default.clone();
        local.pad_stack_template = None;
        let rev = session.revision();
        session.apply(SET_PAD_PROPERTIES, &json!({"footprint": fp_id, "pad": pad_no, "properties": local, "expected_revision": rev})).unwrap();
    }
    let params = json!({"library": "padstack-demo", "definition": "c200h120", "definition_revision": 1, "expected_revision": session.revision()});
    let preview = session.execute(PREVIEW_PAD_STACK_UPDATE, &params).unwrap();
    assert_eq!(preview["updated_count"], 0);
    assert_eq!(preview["skipped_local_only_count"], 1);
    assert_eq!(preview["users"][0]["status"], "skipped_local_only");
    assert_eq!(preview["users"][0]["local_pads_unchanged"], json!(["1", "2"]));
    assert_eq!(preview["preview"], Value::Null);

    let mut apply = params;
    apply["preview"] = json!("0".repeat(64));
    let err = session.execute(APPLY_PAD_STACK_UPDATE, &apply).unwrap_err();
    assert_eq!(err.code(), ErrorCode::InvalidParams);
}
