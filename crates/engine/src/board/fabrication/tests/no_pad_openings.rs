use super::*;
use crate::{
    board::{
        definition::{self, FootprintDefinition},
        pad_stack::{OpeningMode, PadStack},
    },
    persistence::{decode_documents, encode_documents},
};
use std::sync::Arc;

/// An edit applied by pad number to each surface stack of the synthetic footprint.
type StackEdit = fn(&str, &mut PadStack);

/// The synthetic library footprint with 400 µm circular lands and its native encoding.
/// With an edit, the pads become surface stacks before the edit is applied.
fn material_definition(stack: Option<StackEdit>) -> Result<(FootprintDefinition, String), String> {
    let template = definition::basic_components("resistor-0402").ok_or("missing resistor template")?;
    let mut definition = template.as_ref().clone();
    definition.library = "fixture-material".into();
    for pad in &mut definition.pads {
        pad.shape = PadShape::Circle;
        pad.width_nm = 400_000;
        pad.height_nm = 400_000;
        pad.corner_radius_nm = 0;
    }
    if let Some(edit) = stack {
        definition.format = definition::CURRENT_FORMAT.into();
        definition.pad_stacks = definition.pad_stacks();
        definition.pads.clear();
        for pad in &mut definition.pad_stacks {
            if let Some(number) = &pad.number {
                edit(number, &mut pad.stack);
            }
        }
    }
    definition.validate()?;
    let document = String::from_utf8(definition::write_saved(&definition)?).map_err(|error| error.to_string())?;
    Ok((definition, document))
}

/// Pad 1 has no mask and pad 2 has no paste.
fn suppress(number: &str, stack: &mut PadStack) {
    match number {
        "1" => stack.mask.component_side.mode = OpeningMode::None,
        "2" => stack.paste.component_side.mode = OpeningMode::None,
        _ => (),
    }
}

/// Load the same synthetic library footprint with either ordinary pads or two surface stacks.
fn fixture(suppressed: bool, bottom: bool) -> Result<Session, String> {
    let (definition, document) = material_definition(suppressed.then_some(suppress as StackEdit))?;
    Ok(place_fixture_definition(&definition, document, (90, bottom), Point { x_nm: 30_000_001, y_nm: -25_000_003 }, None, None))
}

/// Explicit None removes only the selected pad opening. The choice follows a rotated and
/// flipped footprint to the other side without changing copper or the other material plot.
#[test]
fn none_suppresses_only_the_authored_pad_opening_on_either_side() -> Result<(), String> {
    for bottom in [false, true] {
        let ordinary = fixture(false, bottom)?;
        let suppressed = fixture(true, bottom)?;
        let baseline = view(&ordinary).fabrication_outputs()?;
        let result = view(&suppressed).fabrication_outputs()?;
        let [copper, mask, paste] = surface_files(bottom);
        let [other_copper, other_mask, other_paste] = surface_files(!bottom);
        let (active, opposite) = if bottom { (Side::Back, Side::Front) } else { (Side::Front, Side::Back) };
        let footprint = view(&suppressed).footprints().next().ok_or("missing plotted footprint")?;
        let pad_view = |number: &str| footprint.pads.iter().find(|pad| pad.number == number).ok_or("missing plotted pad");
        let p1 = pad_view("1")?;
        let p2 = pad_view("2")?;
        assert_eq!(p1.aperture_override(active, false), Some(None));
        assert_eq!(p1.aperture_override(active, true), None);
        assert_eq!(p2.aperture_override(active, false), None);
        assert_eq!(p2.aperture_override(active, true), Some(None));
        for pad in [p1, p2] {
            assert_eq!(pad.aperture_override(opposite, false), None);
            assert_eq!(pad.aperture_override(opposite, true), None);
        }
        let center = |number: &str| {
            let pad = pad_view(number)?;
            Ok::<_, String>(Point { x_nm: pad.center.x_nm, y_nm: -pad.center.y_nm })
        };
        let (pad_1, pad_2) = (center("1")?, center("2")?);
        let flashes = |outputs: &[Output], layer| {
            let gerber = read_gerber(outputs, layer);
            assert!(gerber.strokes.is_empty() && gerber.regions.is_empty() && gerber.rounded_flashes.is_empty());
            gerber.flashes
        };
        assert_ne!(pad_1, pad_2);
        let both_pads = |marks: &[(Point, ReadAperture)]| {
            assert_eq!(marks.len(), 2);
            for center in [pad_1, pad_2] {
                assert!(marks.iter().any(|(point, _)| *point == center));
            }
        };
        both_pads(&flashes(&baseline, copper));
        assert_eq!(file(&result, copper.0), file(&baseline, copper.0));
        for (layer, remaining) in [(mask, pad_2), (paste, pad_1)] {
            let baseline_flashes = flashes(&baseline, layer);
            both_pads(&baseline_flashes);
            let expected: Vec<_> = baseline_flashes.into_iter().filter(|(point, _)| *point == remaining).collect();
            assert_eq!(flashes(&result, layer), expected, "{} (back placement: {bottom})", layer.0);
        }
        for layer in [other_copper, other_mask, other_paste] {
            assert!(flashes(&baseline, layer).is_empty());
            assert!(flashes(&result, layer).is_empty());
        }
    }
    Ok(())
}

/// Suppressing both mask and paste on the same pad omits both apertures in Gerber export and
/// `BoardView::aperture_override` while leaving copper and the sibling pad unchanged.
#[test]
fn none_on_both_mask_and_paste_suppresses_both_openings_and_keeps_copper() -> Result<(), String> {
    let suppress_both: StackEdit = |number, stack| {
        if number == "1" {
            stack.mask.component_side.mode = OpeningMode::None;
            stack.paste.component_side.mode = OpeningMode::None;
        }
    };
    let (definition, document) = material_definition(Some(suppress_both))?;
    for bottom in [false, true] {
        let ordinary = fixture(false, bottom)?;
        let suppressed =
            place_fixture_definition(&definition, document.clone(), (90, bottom), Point { x_nm: 30_000_001, y_nm: -25_000_003 }, None, None);
        let (active, opposite) = if bottom { (Side::Back, Side::Front) } else { (Side::Front, Side::Back) };
        let footprint = view(&suppressed).footprints().next().ok_or("missing plotted footprint")?;
        let p1 = footprint.pads.iter().find(|pad| pad.number == "1").ok_or("missing pad 1")?;
        let p2 = footprint.pads.iter().find(|pad| pad.number == "2").ok_or("missing pad 2")?;
        assert_eq!(p1.aperture_override(active, false), Some(None));
        assert_eq!(p1.aperture_override(active, true), Some(None));
        assert_eq!(p1.aperture_override(opposite, false), None);
        assert_eq!(p1.aperture_override(opposite, true), None);
        assert!(p2.stack.is_none());
        let baseline = view(&ordinary).fabrication_outputs()?;
        let result = view(&suppressed).fabrication_outputs()?;
        let [copper, mask, paste] = surface_files(bottom);
        assert_eq!(file(&result, copper.0), file(&baseline, copper.0));
        let pad_2 = Point { x_nm: p2.center.x_nm, y_nm: -p2.center.y_nm };
        for layer in [mask, paste] {
            let flashes = read_gerber(&result, layer).flashes;
            assert_eq!(flashes.len(), 1, "{} (back placement: {bottom})", layer.0);
            assert_eq!(flashes[0].0, pad_2, "{} (back placement: {bottom})", layer.0);
        }
    }
    Ok(())
}

/// Suppression removes only the pad-derived opening: a mask stroke drawn across pad 1 and a
/// paste stroke drawn across pad 2 still plot on the placement side. The export command returns
/// the same layers as the board view and leaves the revision and saved bytes unchanged.
#[test]
fn none_keeps_separately_drawn_mask_and_paste_artwork() {
    for bottom in [false, true] {
        let side = if bottom { Side::Back } else { Side::Front };
        let [_, mask, paste] = surface_files(bottom);
        let mut plots = Vec::new();
        for suppressed in [false, true] {
            let mut s = fixture(suppressed, bottom).unwrap();
            let across = |s: &Session, number: &str| {
                let footprint = view(s).footprints().next().unwrap();
                let center = footprint.pads.iter().find(|pad| pad.number == number).unwrap().center;
                [Point { x_nm: center.x_nm - 100_000, y_nm: center.y_nm }, Point { x_nm: center.x_nm + 100_000, y_nm: center.y_nm }]
            };
            for (purpose, number) in [(LayerPurpose::Mask, "1"), (LayerPurpose::Paste, "2")] {
                let points = across(&s, number);
                let layer = view(&s).layers().into_iter().find(|layer| layer.purpose == purpose && layer.side == Some(side)).unwrap().id;
                s.apply(
                    crate::ADD_DRAWING,
                    &json!({"layer":layer,"points":points,"closed":false,"stroke_nm":100_000,"expected_revision":s.revision()}),
                )
                .unwrap();
            }
            let revision = s.revision();
            let saved = encode_documents(s.snapshot().unwrap()).unwrap();
            let exported = s.execute(EXPORT_FABRICATION, &json!({})).unwrap();
            assert_eq!(s.revision(), revision);
            assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), saved);
            let outputs = view(&s).fabrication_outputs().unwrap();
            let files = exported["fabrication"]["files"].as_array().unwrap();
            for (suffix, _, _) in [mask, paste] {
                let command = files.iter().find(|file| file["name"].as_str().unwrap().ends_with(suffix)).unwrap();
                assert_eq!(command["contents"].as_str().unwrap(), file(&outputs, suffix));
            }
            plots.push(outputs);
        }
        let (ordinary, suppressed) = (&plots[0], &plots[1]);
        for layer in [mask, paste] {
            let before = read_gerber(ordinary, layer);
            let after = read_gerber(suppressed, layer);
            assert_eq!(before.strokes.len(), 1, "{} (back placement: {bottom})", layer.0);
            assert_eq!(after.strokes, before.strokes, "{} (back placement: {bottom})", layer.0);
            assert_eq!(before.flashes.len(), 2);
            assert_eq!(after.flashes.len(), 1, "{} (back placement: {bottom})", layer.0);
            assert!(before.flashes.contains(&after.flashes[0]));
        }
    }
}

/// The pinned stacks keep their authored None through a native save and reopen, and the
/// reopened board plots byte-identical copper, mask and paste layers.
#[test]
fn none_suppression_survives_native_save_and_reopen() {
    for bottom in [false, true] {
        let s = fixture(true, bottom).unwrap();
        let outputs = view(&s).fabrication_outputs().unwrap();
        let bytes = encode_documents(s.snapshot().unwrap()).unwrap();
        let mut reopened = Session::default();
        reopened.open_snapshot(decode_documents(&bytes).unwrap());
        let project = reopened.snapshot().unwrap();
        assert_eq!(encode_documents(project.clone()).unwrap(), bytes);
        let pinned = project.board.definitions.values().find(|definition| definition.library == "fixture-material").unwrap();
        let modes: Vec<_> = pinned
            .pad_stacks
            .iter()
            .map(|pad| (pad.number.as_deref(), pad.stack.mask.component_side.mode, pad.stack.paste.component_side.mode))
            .collect();
        assert_eq!(modes, [(Some("1"), OpeningMode::None, OpeningMode::Rule), (Some("2"), OpeningMode::Rule, OpeningMode::None)]);
        let again = view(&reopened).fabrication_outputs().unwrap();
        let [_, mask, paste] = surface_files(bottom);
        for (suffix, _, _) in surface_files(bottom) {
            assert_eq!(file(&again, suffix), file(&outputs, suffix), "{suffix} (back placement: {bottom})");
        }
        assert_eq!(read_gerber(&again, mask).flashes.len(), 1);
        assert_eq!(read_gerber(&again, paste).flashes.len(), 1);
    }
}

/// Opposite-side None remains library-only. The catalog loads it, but assigning it is refused
/// with the project-use message and leaves the snapshot, revision and Undo history unchanged.
#[test]
fn opposite_side_none_is_refused_without_editing_the_project() {
    let mask: StackEdit = |_, stack| stack.mask.opposite_side.mode = OpeningMode::None;
    let paste: StackEdit = |_, stack| stack.paste.opposite_side.mode = OpeningMode::None;
    for (material, edit) in [("mask", mask), ("paste", paste)] {
        let (definition, document) = material_definition(Some(edit)).unwrap();
        let mut s = Session::default();
        s.apply("project.new", &json!({"create_board":true})).unwrap();
        let manifest =
            json!({"format":crate::library::LIBRARY_FORMAT,"id":definition.library,"name":"Opening test library","license":definition.license})
                .to_string();
        s.execute("library.load_source", &json!({"source":"openings","documents":{"library.json":manifest,"footprints/lands.json":document}}))
            .unwrap();
        s.apply(crate::INITIALIZE_BOARD_SETUP, &json!({"copper_layers":2,"expected_revision":s.revision()})).unwrap();
        s.apply(crate::PLACE_RESISTOR, &json!({"x_nm":0,"y_nm":0,"expected_revision":s.revision()})).unwrap();
        let component = s.project().unwrap().components().next().unwrap().id();
        let before = s.snapshot().unwrap();
        let history = (s.revision(), s.undo.len(), s.redo.len());
        let error = s
            .apply(
                crate::ASSIGN_FOOTPRINT,
                &json!({"component":component,"library":definition.library,"definition":definition.id,
                "definition_revision":definition.revision,"mapping":{"1":"1","2":"2"},"expected_revision":s.revision()}),
            )
            .unwrap_err();
        assert!(error.to_string().contains("cannot be used in projects or boards yet"), "{material}: {error}");
        assert!(Arc::ptr_eq(&before, &s.snapshot().unwrap()), "{material}");
        assert_eq!((s.revision(), s.undo.len(), s.redo.len()), history, "{material}");
    }
}
