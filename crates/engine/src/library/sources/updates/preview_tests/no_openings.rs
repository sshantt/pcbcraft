use super::*;
use crate::{APPLY_FOOTPRINT_REVISION, EXPORT_FABRICATION, persistence::decode_documents};

/// Two 800 x 400 µm rectangular lands; pad 2 flashes at X500000Y0 in the top plots.
fn rectangle_fixture() -> (Session, Documents, Value) {
    fixture_with_original(
        |pad| {
            pad.width_nm = 800_000;
            pad.height_nm = 400_000;
            pad.shape = PadShape::Rectangle;
            pad.corner_radius_nm = 0;
        },
        |_| {},
        false,
    )
}

/// Generate fabrication through the normal command, which must not edit the project.
fn plot(session: &mut Session, suffix: &str) -> String {
    let revision = session.revision();
    let output = session.execute(EXPORT_FABRICATION, &json!({})).unwrap();
    assert_eq!(session.revision(), revision);
    let files = output["fabrication"]["files"].as_array().unwrap();
    files.iter().find(|file| file["name"].as_str().unwrap().ends_with(suffix)).unwrap()["contents"].as_str().unwrap().to_owned()
}

/// Flash commands in one plot, without aperture selections or attributes.
fn flashes(plot: &str) -> Vec<&str> {
    plot.lines().filter(|line| line.ends_with("D03*")).collect()
}

/// A candidate with no mask on pad 2 previews exactly the opening that export later omits.
/// Only mask is flagged; copper does not move, so no contact is reported, and paste is unchanged.
#[test]
fn footprint_preview_reports_none_mask_as_closed_and_matches_gerber_after_apply() {
    let (mut session, mut documents, target) = rectangle_fixture();
    edit_footprint_document(&mut documents, 2, |native| {
        stack_pads(native, 0);
        native["pad_stacks"][1]["stack"]["mask"] = json!({"component_side":{"mode":"none"}});
    });
    session.execute(REMOVE, &json!({"source":"test"})).unwrap();
    load(&mut session, &documents);
    crate::board::drc::tests::outline(&mut session);
    let flash_at_two = "X500000Y0D03*";
    let mask = plot(&mut session, "-Mask_Top.gbr");
    let paste = plot(&mut session, "-Paste_Top.gbr");
    assert_eq!(flashes(&mask).len(), 2);
    assert!(flashes(&mask).contains(&flash_at_two));
    let before = session.snapshot().unwrap();
    let report = session.execute(PREVIEW_FOOTPRINT_REVISION, &target).unwrap();
    assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
    let pads = report["delta"]["pads"].as_array().unwrap();
    assert_eq!(pads.len(), 1);
    let pad = &pads[0];
    assert_eq!(pad["number"], "2");
    assert_eq!(pad["changes"], json!(["mask"]));
    assert_eq!(pad["before"]["mask_sides"], json!(["front"]));
    assert_eq!(pad["before"]["mask_openings"][0]["width_nm"], 800_000);
    assert_eq!(pad["after"]["mask_sides"], json!([]));
    assert_eq!(pad["after"]["mask_openings"], json!([]));
    assert_eq!(pad["before"]["paste_openings"], pad["after"]["paste_openings"]);
    assert_eq!(pad["after"]["paste_sides"], json!(["front"]));
    assert_eq!(pad["loose_ends"], json!([]));
    let mut apply = target;
    apply["expected_revision"] = report["revision"].clone();
    apply["acceptance"] = report["acceptance"].clone();
    apply["mapping"] = json!({"1":"1","2":"2"});
    session.execute(APPLY_FOOTPRINT_REVISION, &apply).unwrap();
    let applied = plot(&mut session, "-Mask_Top.gbr");
    assert_eq!(flashes(&applied).len(), 1);
    assert!(!flashes(&applied).contains(&flash_at_two));
    assert_eq!(flashes(&plot(&mut session, "-Paste_Top.gbr")), flashes(&paste));
}

/// Reopen the saved project with pad 2's pinned paste set to `pinned`, beside a source
/// that offers only revision 2 with pad 2's paste set to `candidate`.
fn reopened_paste(session: &Session, documents: &Documents, pinned: &Value, candidate: &Value) -> Session {
    let mut documents = documents.clone();
    documents.retain(|_, text| {
        let doc: Value = serde_json::from_str(text).unwrap();
        !doc["pads"].is_array() || doc["revision"] == 2
    });
    edit_footprint_document(&mut documents, 2, |doc| {
        stack_pads(doc, 0);
        doc["pad_stacks"][1]["stack"]["paste"] = json!({"component_side":candidate});
    });
    let mut bytes = encode_documents(session.snapshot().unwrap()).unwrap();
    let (_, pin) = bytes.iter_mut().find(|(path, _)| path.starts_with("library/footprints/") && path.ends_with(".r1.json")).unwrap();
    let mut doc: Value = serde_json::from_slice(pin).unwrap();
    stack_pads(&mut doc, 0);
    doc["pad_stacks"][1]["stack"]["paste"] = json!({"component_side":pinned});
    *pin = serde_json::to_vec(&doc).unwrap();
    let mut reopened = Session::default();
    reopened.open_snapshot(decode_documents(&bytes).unwrap());
    load(&mut reopened, &documents);
    reopened
}

/// Explicit None and a shrink that closes the 400 µm side are the same closed paste, in either
/// direction. A shrink one nanometre smaller leaves a 2 nm opening, which is a paste change.
#[test]
fn footprint_preview_treats_none_and_collapsed_expansion_as_the_same_closed_opening() {
    let (session, documents, target) = rectangle_fixture();
    let none = json!({"mode":"none"});
    let collapsed = json!({"mode":"expansion","expansion_nm":-200_000});
    for (pinned, candidate) in [(&none, &collapsed), (&collapsed, &none)] {
        let mut reopened = reopened_paste(&session, &documents, pinned, candidate);
        let report = reopened.execute(PREVIEW_FOOTPRINT_REVISION, &target).unwrap();
        assert_eq!(report["delta"]["pads"], json!([]), "{pinned} -> {candidate}");
    }
    let open = json!({"mode":"expansion","expansion_nm":-199_999});
    let mut reopened = reopened_paste(&session, &documents, &none, &open);
    let report = reopened.execute(PREVIEW_FOOTPRINT_REVISION, &target).unwrap();
    let pad = &report["delta"]["pads"][0];
    assert_eq!(pad["number"], "2");
    assert_eq!(pad["changes"], json!(["paste"]));
    assert_eq!(pad["before"]["paste_sides"], json!([]));
    assert_eq!(pad["before"]["paste_openings"], json!([]));
    assert_eq!(pad["after"]["paste_sides"], json!(["front"]));
    assert_eq!(pad["after"]["paste_openings"][0]["width_nm"], 400_002);
    assert_eq!(pad["after"]["paste_openings"][0]["height_nm"], 2);
    assert_eq!(pad["before"]["mask_openings"], pad["after"]["mask_openings"]);
    assert_eq!(pad["loose_ends"], json!([]));
}

/// A candidate with None on the opposite side is refused before any comparison, leaving the
/// snapshot, revision and Undo history unchanged.
#[test]
fn footprint_preview_refuses_opposite_side_none_candidate() {
    for material in ["mask", "paste"] {
        let (mut session, mut documents, target) = rectangle_fixture();
        edit_footprint_document(&mut documents, 2, |native| {
            stack_pads(native, 0);
            native["pad_stacks"][1]["stack"][material] = json!({"opposite_side":{"mode":"none"}});
        });
        session.execute(REMOVE, &json!({"source":"test"})).unwrap();
        load(&mut session, &documents);
        let before = session.snapshot().unwrap();
        let history = (session.revision(), session.undo.len(), session.redo.len());
        let error = session.execute(PREVIEW_FOOTPRINT_REVISION, &target).unwrap_err();
        assert!(error.to_string().contains("cannot be used in projects or boards yet"), "{material}: {error}");
        assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
        assert_eq!((session.revision(), session.undo.len(), session.redo.len()), history);
    }
}
