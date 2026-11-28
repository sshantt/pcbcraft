use super::*;
use crate::board::{definition, pad_stack::OpeningMode};

/// Load the same synthetic library footprint with either ordinary pads or two surface stacks.
/// On the stacks, pad 1 has no mask and pad 2 has no paste.
fn fixture(suppress: bool, bottom: bool) -> Result<Session, String> {
    let template = definition::basic_components("resistor-0402").ok_or("missing resistor template")?;
    let mut definition = template.as_ref().clone();
    definition.library = "fixture-material".into();
    for pad in &mut definition.pads {
        pad.shape = PadShape::Circle;
        pad.width_nm = 400_000;
        pad.height_nm = 400_000;
        pad.corner_radius_nm = 0;
    }
    if suppress {
        definition.format = definition::CURRENT_FORMAT.into();
        definition.pad_stacks = definition.pad_stacks();
        definition.pads.clear();
        for pad in &mut definition.pad_stacks {
            match pad.number.as_deref() {
                Some("1") => pad.stack.mask.component_side.mode = OpeningMode::None,
                Some("2") => pad.stack.paste.component_side.mode = OpeningMode::None,
                _ => (),
            }
        }
    }
    definition.validate()?;
    let document = String::from_utf8(definition::write_saved(&definition)?).map_err(|error| error.to_string())?;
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
        let footprint = view(&suppressed).footprints().next().ok_or("missing plotted footprint")?;
        let center = |number: &str| {
            let pad = footprint.pads.iter().find(|pad| pad.number == number).ok_or("missing plotted pad")?;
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
