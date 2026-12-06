use super::*;

const CENTER: Point = Point { x_nm: 1_251_003, y_nm: -933_011 };
const FRONT_LAND: LandGeometry =
    LandGeometry { width_nm: 1_500_000, height_nm: 1_500_000, rotation: 0, shape: PadShape::Circle, corner_radius_nm: 0 };
const OPPOSITE_LAND: LandGeometry =
    LandGeometry { width_nm: 2_500_000, height_nm: 2_500_000, rotation: 25, shape: PadShape::Rectangle, corner_radius_nm: 0 };
const DRILL_NM: i64 = 850_000;

/// Two independent board setups use different physical UUIDs. Flipping swaps the special land
/// while the through drill still spans the board in the same physical order.
#[test]
fn plated_stack_resolves_different_surfaces_and_one_hole_on_two_boards() {
    let pad = PlatedPadStack::new(CENTER, FRONT_LAND, Some(OPPOSITE_LAND), DRILL_NM).unwrap();
    let origin = Point { x_nm: 24_711_000, y_nm: 18_921_000 };
    let first = BoardSetup::preset(2).unwrap();
    let second = BoardSetup::preset(4).unwrap();
    let foreign = second.layers()[0].id;
    for setup in [&first, &second] {
        for bottom in [false, true] {
            let (x, y) = super::super::rotate(if bottom { -CENTER.x_nm } else { CENTER.x_nm }, CENTER.y_nm, 53);
            let expected_center = Point { x_nm: origin.x_nm + x, y_nm: origin.y_nm + y };
            let stack = pad.resolve(setup, origin, 53, bottom).unwrap();
            let order = stack.copper_layers();
            assert_eq!(order.len(), if std::ptr::eq(setup, &first) { 2 } else { 4 });
            assert_eq!(stack.drill(), (expected_center, DRILL_NM, order));
            let opposite = if bottom { order[0] } else { *order.last().unwrap() };
            for layer in order {
                let land = stack.copper_land_on(*layer).unwrap();
                let expected = if *layer == opposite { OPPOSITE_LAND } else { FRONT_LAND };
                assert_eq!(land.center, expected_center);
                assert_eq!(land.shape, expected.shape);
                assert_eq!(land.size_nm, (expected.width_nm, expected.height_nm));
                let corners = expected.local_corners(CENTER).map(|point| {
                    let (x, y) = super::super::rotate(if bottom { -point.x_nm } else { point.x_nm }, point.y_nm, 53);
                    Point { x_nm: origin.x_nm + x, y_nm: origin.y_nm + y }
                });
                assert_eq!(land.corners, corners);
            }
            let technical = setup.layers().iter().find(|layer| layer.side.is_some() && !order.contains(&layer.id)).unwrap().id;
            assert!(stack.copper_land_on(technical).is_none());
            if std::ptr::eq(setup, &first) {
                assert!(stack.copper_land_on(foreign).is_none());
            }
        }
    }
}

/// Keep a bad override from falling back to default copper or silently widening the drill.
#[test]
fn rejects_invalid_opposite_geometry_and_unsafe_placement() {
    let too_small = LandGeometry { width_nm: DRILL_NM, ..OPPOSITE_LAND };
    assert!(PlatedPadStack::new(CENTER, FRONT_LAND, Some(too_small.clone()), DRILL_NM).unwrap_err().contains("opposite"));
    assert!(PlatedPadStack::new(CENTER, too_small, Some(OPPOSITE_LAND), DRILL_NM).unwrap_err().contains("default"));
    assert!(PlatedPadStack::new(CENTER, FRONT_LAND, Some(OPPOSITE_LAND), 0).is_err());

    let stack = PlatedPadStack::new(CENTER, FRONT_LAND, None, DRILL_NM).unwrap();
    let setup = BoardSetup::preset(2).unwrap();
    assert!(stack.resolve(&setup, Point { x_nm: i64::MAX, y_nm: 0 }, 0, false).is_err());
    assert!(stack.resolve(&setup, CENTER, 360, false).is_err());
    let resolved = stack.resolve(&setup, CENTER, 0, false).unwrap();
    let [front, back] = resolved.copper_layers() else { panic!("expected two copper layers") };
    assert_eq!(resolved.copper_land_on(*front), resolved.copper_land_on(*back));
}

fn placed_padstack(default: LandGeometry, opposite: LandGeometry) -> crate::Session {
    use crate::board::definition::{PADSTACK_FORMAT, basic_components, read_saved, write_saved};
    use crate::{ASSIGN_FOOTPRINT, INITIALIZE_BOARD_SETUP, PLACE_ASSIGNED_FOOTPRINT, PLACE_RESISTOR, Session};
    use serde_json::json;

    let mut definition = basic_components("header-1x02-254").unwrap().as_ref().clone();
    definition.library = "original-padstack".into();
    definition.id = "dual-face".into();
    definition.revision = 1;
    definition.format = PADSTACK_FORMAT.into();
    let pad = &mut definition.pads[0];
    pad.shape = default.shape;
    pad.width_nm = default.width_nm;
    pad.height_nm = default.height_nm;
    pad.rotation = default.rotation;
    pad.corner_radius_nm = default.corner_radius_nm;
    pad.drill_nm = Some(DRILL_NM);
    pad.opposite_copper = Some(opposite);
    definition.validate().unwrap();
    let file = write_saved(&definition).unwrap();
    assert_eq!(read_saved(&file).unwrap().as_ref(), &definition);

    let manifest = json!({"format":crate::library::LIBRARY_FORMAT,"id":definition.library,"name":"Original padstack","license":definition.license});
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    session
        .execute(
            "library.load_source",
            &json!({"source":"padstack-fixture","documents":{
                "library.json":manifest.to_string(),
                "footprints/dual-face.json":String::from_utf8(file).unwrap()
            }}),
        )
        .unwrap();
    session.apply(INITIALIZE_BOARD_SETUP, &json!({"copper_layers":4,"expected_revision":session.revision()})).unwrap();
    session.apply(PLACE_RESISTOR, &json!({"x_nm":0,"y_nm":0,"expected_revision":session.revision()})).unwrap();
    let component = session.project().unwrap().components().next().unwrap().id();
    session
        .apply(
            ASSIGN_FOOTPRINT,
            &json!({"component":component,"library":definition.library,"definition":definition.id,
            "definition_revision":1,"mapping":{"1":"1","2":"2"},"expected_revision":session.revision()}),
        )
        .unwrap();
    session
        .apply(PLACE_ASSIGNED_FOOTPRINT, &json!({"component":component,"x_nm":10_000_000,"y_nm":10_000_000,"expected_revision":session.revision()}))
        .unwrap();
    session
}

/// A command-authored through-hole footprint with distinct front and back contours.
pub(in crate::board) fn route_edit_fixture() -> crate::Session {
    placed_padstack(FRONT_LAND, LandGeometry { rotation: 0, ..OPPOSITE_LAND })
}

/// The local via contact scan includes wider opposite copper, also when an explicit layer
/// override offsets the land beyond the reach of either unshifted pad.
#[test]
fn via_contact_prefilter_includes_wider_and_offset_padstack_lands() {
    use crate::board::track::{Via, tests::view, via_touches_copper};
    use serde_json::json;

    let mut session = placed_padstack(FRONT_LAND, LandGeometry { rotation: 0, ..OPPOSITE_LAND });
    let footprint = view(&session).footprints().next().unwrap();
    let pad = &footprint.pads[0];
    let id = footprint.id;
    let number = pad.number.clone();
    let mut via = Via {
        id: uuid::Uuid::nil(),
        net_assignment: None,
        protection: None,
        locked: false,
        at: Point { x_nm: pad.center.x_nm, y_nm: pad.center.y_nm + 1_350_000 },
        diameter_nm: 600_000,
        drill_nm: 300_000,
        test_points: Default::default(),
    };
    assert!(via_touches_copper(view(&session), &via).unwrap());

    let mut properties = view(&session).pad_properties(&id, &number).unwrap().effective.clone();
    properties.adopt_legacy_stack();
    let LayerFeature::Shape { land } = &mut properties.pad_stack.as_mut().unwrap().copper[0].feature else { panic!("expected opposite copper") };
    land.offset.y_nm = 300_000;
    session.apply(SET_PAD_PROPERTIES, &json!({"footprint":id,"pad":number,"properties":properties,"expected_revision":session.revision()})).unwrap();
    via.at.y_nm += 400_000;
    assert!(via_touches_copper(view(&session), &via).unwrap());
    via.at.y_nm += 200_000;
    assert!(!via_touches_copper(view(&session), &via).unwrap());
}

#[test]
fn a_flip_that_would_detach_an_off_center_track_leaves_the_board_unchanged() {
    use crate::board::track::{ADD_TRACKS, tests::view};
    use crate::persistence::encode_packed;
    use serde_json::json;

    let mut session = placed_padstack(FRONT_LAND, LandGeometry { rotation: 0, ..OPPOSITE_LAND });
    let footprint = view(&session).footprints().next().unwrap();
    let pad = &footprint.pads[0];
    let Some(CopperLayers::Resolved { layers, .. }) = &pad.copper_layers else { panic!("expected physical layers") };
    let layer = *layers.last().unwrap();
    let start = Point { x_nm: pad.center.x_nm - 1_000_000, y_nm: pad.center.y_nm + 1_000_000 };
    let end = Point { x_nm: start.x_nm - 1_500_000, y_nm: start.y_nm };
    let id = footprint.id;
    let position = footprint.position;
    session.apply(ADD_TRACKS, &json!({"layer":layer,"width_nm":100_000,"points":[start,end],"expected_revision":session.revision()})).unwrap();

    let revision = session.revision();
    let before = encode_packed(session.snapshot().unwrap()).unwrap();
    let preview = view(&session).carried_tracks(&id, position, 0, true);
    assert!(preview.unwrap_err().contains("would disconnect an attached track"));
    let result = session.apply(
        crate::SET_FOOTPRINT_TRANSFORM,
        &json!({"footprint":id,"x_nm":position.x_nm,"y_nm":position.y_nm,"rotation":0,"side":"back","expected_revision":revision}),
    );
    assert!(result.unwrap_err().to_string().contains("would disconnect an attached track"));
    assert_eq!(session.revision(), revision);
    assert_eq!(encode_packed(session.snapshot().unwrap()).unwrap(), before);
}

/// Place a v8 library footprint through ordinary commands, reopen without the library source,
/// and verify that routing and manufacturing use the effective lands of one physical pad.
#[test]
fn native_opposite_land_survives_offline_reopen_and_drills_once() {
    use crate::Session;
    use crate::board::{
        drc::tests::outline,
        track::{CopperItems, islands_with_arcs, lands},
    };
    use crate::persistence::{decode_packed, encode_packed};

    let mut session = placed_padstack(FRONT_LAND, LandGeometry { rotation: 0, ..OPPOSITE_LAND });
    outline(&mut session);
    let packed = encode_packed(session.snapshot().unwrap()).unwrap();
    let mut offline = Session::default();
    offline.open_snapshot(decode_packed(&packed).unwrap().project);
    let board = offline.project().unwrap().boards().next().unwrap();
    let footprint = board.footprints().next().unwrap();
    let pad = &footprint.pads[0];
    let Some(CopperLayers::Resolved { layers, .. }) = &pad.copper_layers else { panic!("expected physical layers") };
    let front_layer = layers[0];
    let back_layer = layers[3];
    assert_eq!(pad.copper_land_on(front_layer).unwrap().shape, PadShape::Circle);
    assert_eq!(pad.copper_land_on(back_layer).unwrap().shape, PadShape::Rectangle);
    let specimen = Point { x_nm: pad.center.x_nm, y_nm: pad.center.y_nm + 1_100_000 };
    assert!(!pad.copper_land_on(front_layer).unwrap().contains_point(specimen));
    assert!(pad.copper_land_on(back_layer).unwrap().contains_point(specimen));
    assert_eq!(pad.drill_nm, Some(DRILL_NM));

    let track = |layer, x| crate::board::track::Track {
        id: Uuid::from_u128(x),
        layer,
        start: specimen,
        end: Point { x_nm: specimen.x_nm, y_nm: specimen.y_nm + 1_500_000 },
        width_nm: 100_000,
        locked: false,
    };
    let back_track = track(back_layer, 301);
    let front_track = track(front_layer, 302);
    let tracks = [back_track.clone(), front_track.clone()];
    let lands = lands(board);
    let (copper, _) = islands_with_arcs(CopperItems { lands: &lands, tracks: &tracks, vias: &[], arcs: &[] }).unwrap();
    assert_eq!(copper.pads[&(footprint.id.clone(), pad.number.clone())], copper.tracks[&back_track.id]);
    assert_ne!(copper.tracks[&front_track.id], copper.tracks[&back_track.id]);

    let output = board.fabrication_outputs().unwrap();
    let top = output.iter().find(|file| file.name.ends_with("-Top.gbr")).unwrap();
    let bottom = output.iter().find(|file| file.name.ends_with("-Bottom.gbr")).unwrap();
    assert!(top.contents.contains("C,1.500000"));
    assert!(bottom.contents.contains("R,2.500000X2.500000"));
    let drill = output.iter().find(|file| file.name.ends_with("-PTH.drl")).unwrap();
    assert_eq!(drill.contents.lines().filter(|line| line.starts_with('X')).count(), 2);
    assert_eq!(encode_packed(offline.snapshot().unwrap()).unwrap(), packed);
}

#[test]
fn opposite_obround_flash_and_mask_use_their_own_rotation() {
    use crate::board::{drc::tests::outline, track::tests::view};
    use serde_json::json;

    let opposite = LandGeometry { shape: PadShape::Oval, height_nm: 1_500_000, rotation: 0, ..OPPOSITE_LAND };
    for bottom in [false, true] {
        let export = |rotation| {
            let mut session = placed_padstack(LandGeometry { rotation, ..FRONT_LAND }, opposite.clone());
            outline(&mut session);
            if bottom {
                let footprint = view(&session).footprints().next().unwrap();
                session
                    .apply(
                        crate::SET_FOOTPRINT_TRANSFORM,
                        &json!({"footprint":footprint.id,"x_nm":footprint.position.x_nm,"y_nm":footprint.position.y_nm,
                        "rotation":0,"side":"back","expected_revision":session.revision()}),
                    )
                    .unwrap();
            }
            let output = view(&session).fabrication_outputs().unwrap();
            let (copper, mask) = if bottom { ("-Top.gbr", "-Mask_Top.gbr") } else { ("-Bottom.gbr", "-Mask_Bottom.gbr") };
            [copper, mask].map(|suffix| output.iter().find(|file| file.name.ends_with(suffix)).unwrap().contents.clone())
        };

        let baseline = export(0);
        let rotated = export(25);
        for ((file, baseline), function) in rotated.iter().zip(baseline).zip(["ComponentPad", "Material"]) {
            let function = format!("%TA.AperFunction,{function}*%");
            let lines: Vec<_> = file.lines().collect();
            assert!(lines.windows(2).any(|pair| pair[0] == function && pair[1].contains("O,2.500000X1.500000*%")), "{file}");
            assert_eq!(*file, baseline);
        }
    }
}

/// Optional overrides must be explicit and confined to a newer format and circular plated holes.
#[test]
fn version_eight_refuses_null_or_unqualified_overrides() {
    use crate::board::definition::{PADSTACK_FORMAT, basic_components, read_saved};
    use serde_json::json;
    let definition = basic_components("header-1x02-254").unwrap();
    let legacy = serde_json::to_value(definition.as_ref()).unwrap();
    let mut next = legacy.clone();
    next["format"] = json!(PADSTACK_FORMAT);
    assert!(read_saved(next.to_string().as_bytes()).is_err());
    next["pads"][0]["opposite_copper"] = serde_json::to_value(OPPOSITE_LAND).unwrap();
    assert!(read_saved(next.to_string().as_bytes()).is_ok());
    let mut incompatible = next.clone();
    incompatible["format"] = legacy["format"].clone();
    assert!(read_saved(incompatible.to_string().as_bytes()).is_err());
    next["pads"][0]["opposite_copper"] = serde_json::Value::Null;
    assert!(read_saved(next.to_string().as_bytes()).is_err());
}

#[test]
fn odd_rectangular_land_needs_a_positive_projected_ring() {
    let tangent = LandGeometry { width_nm: DRILL_NM + 1, rotation: 0, ..OPPOSITE_LAND };
    let positive = LandGeometry { width_nm: DRILL_NM + 2, ..tangent.clone() };
    assert!(PlatedPadStack::new(CENTER, FRONT_LAND, Some(tangent.clone()), DRILL_NM).is_err());
    assert!(PlatedPadStack::new(CENTER, tangent, Some(OPPOSITE_LAND), DRILL_NM).is_err());
    assert!(PlatedPadStack::new(CENTER, FRONT_LAND, Some(positive), DRILL_NM).is_ok());
}

/// A local override changes the addressed physical pad and preserves its drill, connections,
/// library data, and layer-specific manufacturing intent through native Save/Open.
#[test]
fn placed_pad_stack_overrides_survive_offline_and_reset() {
    use crate::board::track::{ADD_TRACKS, tests::view};
    use crate::persistence::{decode_packed, encode_packed};
    use serde_json::json;

    let mut session = placed_padstack(FRONT_LAND, LandGeometry { rotation: 0, ..OPPOSITE_LAND });
    session.apply(crate::PLACE_RESISTOR, &json!({"x_nm":10_000_000,"y_nm":0,"expected_revision":session.revision()})).unwrap();
    let second_component = session.project().unwrap().components().last().unwrap().id();
    session
        .apply(
            crate::ASSIGN_FOOTPRINT,
            &json!({"component":second_component,"library":"original-padstack","definition":"dual-face",
        "definition_revision":1,"mapping":{"1":"1","2":"2"},"expected_revision":session.revision()}),
        )
        .unwrap();
    session
        .apply(
            crate::PLACE_ASSIGNED_FOOTPRINT,
            &json!({"component":second_component,"x_nm":20_000_000,"y_nm":10_000_000,
        "expected_revision":session.revision()}),
        )
        .unwrap();
    let other = view(&session).footprints().find(|footprint| footprint.component == second_component).unwrap().id;
    let first = view(&session).footprints().next().unwrap();
    let footprint = first.id;
    let center = first.pads[0].center;
    let order = copper_order(view(&session).setup().unwrap());
    let default = view(&session).pad_properties(&footprint, "1").unwrap().default.clone();
    let mut revised = default.clone();
    revised.adopt_legacy_stack();
    let stack = revised.pad_stack.as_deref_mut().unwrap();
    stack.copper.extend([
        CopperOverride {
            layer: CopperSelector::Inner { index: 1 },
            feature: LayerFeature::Shape {
                land: OffsetLand {
                    geometry: LandGeometry { width_nm: 1_800_000, height_nm: 1_400_000, rotation: 0, ..OPPOSITE_LAND },
                    offset: Point { x_nm: 80_000, y_nm: 0 },
                },
            },
        },
        CopperOverride { layer: CopperSelector::Inner { index: 2 }, feature: LayerFeature::Omitted },
    ]);
    stack.mounting_mask = Some(LayerFeature::Shape {
        land: OffsetLand { geometry: LandGeometry { width_nm: 2_000_000, height_nm: 2_000_000, ..FRONT_LAND }, offset: Point { x_nm: 0, y_nm: 0 } },
    });
    stack.opposite_mask = Some(LayerFeature::Omitted);
    session.apply(SET_PAD_PROPERTIES, &json!({"footprint":footprint,"pad":"1","properties":revised,"expected_revision":session.revision()})).unwrap();

    let board = view(&session);
    let pad = board.footprint(&footprint).unwrap().pads.remove(0);
    assert_eq!(pad.drill_nm, Some(DRILL_NM));
    assert_eq!(pad.copper_land_on(order[1]).unwrap().center.x_nm, center.x_nm + 80_000);
    assert!(pad.copper_land_on(order[2]).is_none());
    assert_eq!(pad.aperture_override(crate::board::setup::Side::Front, false).flatten().unwrap().size_nm, (2_000_000, 2_000_000));
    assert_eq!(pad.aperture_override(crate::board::setup::Side::Back, false), Some(None));
    assert_eq!(board.pad_properties(&footprint, "1").unwrap().default, &default);
    assert!(!board.pad_properties(&footprint, "2").unwrap().overridden);

    assert_eq!(board.pad_properties(&other, "1").unwrap().effective, &default);
    assert!(!board.pad_properties(&other, "1").unwrap().overridden);

    let beyond = Point { x_nm: center.x_nm, y_nm: center.y_nm + 2_000_000 };
    session.apply(ADD_TRACKS, &json!({"layer":order[2],"width_nm":100_000,"points":[center,beyond],"expected_revision":session.revision()})).unwrap();
    let board = view(&session);
    let islands = board.copper().unwrap();
    assert_eq!(islands.pads[&(footprint.clone(), "1".to_owned())], islands.tracks[&board.tracks()[0].id]);

    let bytes = encode_packed(session.snapshot().unwrap()).unwrap();
    let mut reopened = crate::Session::default();
    reopened.open_snapshot(decode_packed(&bytes).unwrap().project);
    assert_eq!(encode_packed(reopened.snapshot().unwrap()).unwrap(), bytes);
    assert!(view(&reopened).pad_properties(&footprint, "1").unwrap().overridden);
    reopened.apply(SET_PAD_PROPERTIES, &json!({"footprint":footprint,"pad":"1","properties":null,"expected_revision":reopened.revision()})).unwrap();
    assert_eq!(view(&reopened).pad_properties(&footprint, "1").unwrap().effective, &default);
    reopened.apply("edit.undo", &serde_json::Value::Null).unwrap();
    assert_eq!(encode_packed(reopened.snapshot().unwrap()).unwrap(), bytes);
}

/// Fabrication uses separate process geometry, including an aperture on the opposite face
/// from the only copper land. Flipping mirrors these relative settings onto the other faces.
#[test]
fn surface_pad_mask_and_paste_export_independently_and_follow_flips() {
    use crate::board::{drc::tests::outline, track::tests::view};
    use serde_json::json;
    let mut session = crate::Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    for (command, mut params) in [
        (crate::PLACE_RESISTOR, json!({"x_nm":0,"y_nm":0})),
        (crate::INITIALIZE_BOARD_SETUP, json!({"copper_layers":2})),
        (
            crate::PLACE_FOOTPRINT,
            json!({"symbol":"symbol-2","definition":"resistor-0402","mapping":{"1":"1","2":"2"},"x_nm":10_000_000,"y_nm":10_000_000}),
        ),
    ] {
        params["expected_revision"] = json!(session.revision());
        session.apply(command, &params).unwrap();
    }
    outline(&mut session);
    let placement = view(&session).footprints().next().unwrap();
    let id = placement.id;
    let origin = placement.position;
    let mut pad = view(&session).pad_properties(&id, "1").unwrap().effective.clone();
    let disc = |width_nm| LayerFeature::Shape {
        land: OffsetLand { geometry: LandGeometry { width_nm, height_nm: width_nm, ..FRONT_LAND }, offset: Point { x_nm: 0, y_nm: 0 } },
    };
    pad.pad_stack = Some(Box::new(PadStack {
        mounting_mask: Some(disc(900_000)),
        mounting_paste: Some(LayerFeature::Omitted),
        opposite_paste: Some(disc(250_000)),
        ..PadStack::default()
    }));
    session.apply(SET_PAD_PROPERTIES, &json!({"footprint":id,"pad":"1","properties":pad,"expected_revision":session.revision()})).unwrap();
    for bottom in [false, true] {
        if bottom {
            session
                .apply(
                    crate::SET_FOOTPRINT_TRANSFORM,
                    &json!({"footprint":id,"x_nm":origin.x_nm,"y_nm":origin.y_nm,"rotation":90,
                "side":"back","expected_revision":session.revision()}),
                )
                .unwrap();
        }
        let output = view(&session).fabrication_outputs().unwrap();
        let file = |suffix| &output.iter().find(|file| file.name.ends_with(suffix)).unwrap().contents;
        let (mounting_mask, other_paste, mounting_copper) =
            if bottom { ("-Mask_Bottom.gbr", "-Paste_Top.gbr", "-Bottom.gbr") } else { ("-Mask_Top.gbr", "-Paste_Bottom.gbr", "-Top.gbr") };
        assert!(file(mounting_mask).contains("C,0.900000*%"));
        assert!(file(other_paste).contains("C,0.250000*%"));
        assert!(!file(mounting_copper).contains("C,0.900000*%"));
        assert!(!file("-PTH.drl").lines().any(|line| line.starts_with('X')));
    }
}

/// A width-only override on an unconfigured board survives a native round trip.
#[test]
fn pad_stack_reopen_allows_uniform_override_without_stackup() {
    use crate::board::track::tests::view;
    use crate::persistence::{decode_packed, encode_packed};
    use serde_json::json;

    let mut session = crate::Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    session.apply(crate::PLACE_RESISTOR, &json!({"x_nm":0,"y_nm":0,"expected_revision":session.revision()})).unwrap();
    let symbol = session.project().unwrap().symbols().last().unwrap().id();
    session
        .apply(crate::PLACE_FOOTPRINT, &json!({"symbol":symbol,"definition":"resistor-0402","mapping":{"1":"1","2":"2"},"x_nm":0,"y_nm":0,"expected_revision":session.revision()}))
        .unwrap();
    let board = view(&session);
    assert!(board.setup().is_none());
    let footprint = board.footprints().next().unwrap().id;
    let mut properties = board.pad_properties(&footprint, "1").unwrap().effective.clone();
    properties.width_nm += 30_000;
    session
        .apply(SET_PAD_PROPERTIES, &json!({"footprint":footprint,"pad":"1","properties":properties,"expected_revision":session.revision()}))
        .unwrap();
    let encoded = encode_packed(session.snapshot().unwrap()).unwrap();
    let project = decode_packed(&encoded).unwrap().project;
    let reopened = project.board_view(project.board_target().unwrap()).unwrap();
    assert!(reopened.setup().is_none());
    assert_eq!(reopened.pad_properties(&footprint, "1").unwrap().effective, &properties);

    properties.pad_stack = Some(Box::new(PadStack { mounting_mask: Some(LayerFeature::Omitted), ..PadStack::default() }));
    assert!(
        session
            .apply(SET_PAD_PROPERTIES, &json!({"footprint":footprint,"pad":"1","properties":properties,"expected_revision":session.revision()}))
            .is_err()
    );
    assert_eq!(encode_packed(session.snapshot().unwrap()).unwrap(), encoded);
}

/// Bounds include effective copper even when every physical layer replaces or omits its default.
#[test]
fn pad_stack_bounds_exclude_a_fully_shadowed_land() {
    use crate::board::track::tests::view;
    use serde_json::json;

    let mut session = placed_padstack(FRONT_LAND, OPPOSITE_LAND);
    let board = view(&session);
    let footprint = board.footprints().next().unwrap().id;
    let mut properties = board.pad_properties(&footprint, "1").unwrap().effective.clone();
    properties.adopt_legacy_stack();
    let stack = properties.pad_stack.as_mut().unwrap();
    stack.copper.extend(
        [CopperSelector::Mounting, CopperSelector::Inner { index: 1 }, CopperSelector::Inner { index: 2 }]
            .map(|layer| CopperOverride { layer, feature: LayerFeature::Omitted }),
    );
    session
        .apply(SET_PAD_PROPERTIES, &json!({"footprint":footprint,"pad":"1","properties":properties,"expected_revision":session.revision()}))
        .unwrap();
    let pad = view(&session).footprint(&footprint).unwrap().pads.remove(0);
    assert_eq!(pad.copper_lands().map(|land| land.size_nm).collect::<Vec<_>>(), [(OPPOSITE_LAND.width_nm, OPPOSITE_LAND.height_nm)]);
}

/// One 200 µm square paste window, offset from the pad center in pad-local coordinates.
fn window(x_nm: i64, y_nm: i64) -> OffsetLand {
    OffsetLand {
        geometry: LandGeometry { width_nm: 200_000, height_nm: 200_000, rotation: 0, shape: PadShape::Rectangle, corner_radius_nm: 0 },
        offset: Point { x_nm, y_nm },
    }
}

/// A 2×2 window pattern with 60 µm webs on the 600 µm rounded 0402 land.
fn windows() -> Vec<OffsetLand> {
    [(-130_000, -130_000), (130_000, -130_000), (-130_000, 130_000), (130_000, 130_000)].map(|(x, y)| window(x, y)).into()
}

/// The built-in 0402 resistor in format 15 with windowed paste on pad 1.
fn windowed_resistor() -> crate::board::definition::FootprintDefinition {
    use crate::board::definition::{WINDOWED_PASTE_FORMAT, basic_components};
    let mut definition = (*basic_components("resistor-0402").unwrap()).clone();
    definition.format = WINDOWED_PASTE_FORMAT.into();
    definition.pads[0].pad_stack = Some(Box::new(PadStack { mounting_paste_openings: windows(), ..PadStack::default() }));
    definition
}

/// Separate openings need format 15 or 21, survive a native round trip byte for byte, and stay out
/// of files without them. A single opening keeps its format 9 encoding. A format 14 file that
/// carries a list is refused on read and write, and format 15 is refused without a list.
#[test]
fn windowed_paste_openings_round_trip_and_need_format_15() {
    use crate::board::definition::{LAYER_PADSTACK_FORMAT, USER_ARTWORK_FORMAT, WINDOWED_PASTE_FORMAT, basic_components, read_saved, write_saved};
    use serde_json::Value;

    let original = (*basic_components("resistor-0402").unwrap()).clone();
    let plain = write_saved(&original).unwrap();
    assert_eq!(write_saved(&read_saved(&plain).unwrap()).unwrap(), plain);
    assert!(!String::from_utf8_lossy(&plain).contains("paste_openings"));

    let mut definition = windowed_resistor();
    definition.validate().unwrap();
    let bytes = write_saved(&definition).unwrap();
    let reopened = read_saved(&bytes).unwrap();
    assert_eq!(*reopened, definition);
    assert_eq!(write_saved(&reopened).unwrap(), bytes);
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["format"], WINDOWED_PASTE_FORMAT);
    assert_eq!(value["pads"][0]["pad_stack"]["mounting_paste_openings"].as_array().unwrap().len(), 4);
    assert!(value["pads"][0]["pad_stack"].get("opposite_paste_openings").is_none());
    assert!(value["pads"][1].get("pad_stack").is_none());

    // The closed format 14 vocabulary does not gain the list, on read or on write.
    let required = format!("separate paste openings require {WINDOWED_PASTE_FORMAT}");
    let mut older = value.clone();
    older["format"] = USER_ARTWORK_FORMAT.into();
    let error = read_saved(&serde_json::to_vec(&older).unwrap()).unwrap_err();
    assert!(error.contains(&required), "unexpected error: {error}");
    for format in [USER_ARTWORK_FORMAT, LAYER_PADSTACK_FORMAT] {
        definition.format = format.into();
        assert!(write_saved(&definition).unwrap_err().contains(&required));
    }
    // Format 15 requires a list, so a definition without one is refused in that format.
    let mut unwindowed = (*basic_components("resistor-0402").unwrap()).clone();
    unwindowed.format = WINDOWED_PASTE_FORMAT.into();
    assert!(unwindowed.validate().unwrap_err().contains(&required));

    let mut single = original.clone();
    single.format = LAYER_PADSTACK_FORMAT.into();
    single.pads[0].pad_stack = Some(Box::new(PadStack { mounting_paste: Some(LayerFeature::Shape { land: window(0, 0) }), ..PadStack::default() }));
    single.validate().unwrap();
    let single_bytes = write_saved(&single).unwrap();
    assert!(!String::from_utf8_lossy(&single_bytes).contains("paste_openings"));
    assert_eq!(write_saved(&read_saved(&single_bytes).unwrap()).unwrap(), single_bytes);

    for count in [0, 1, MAX_PASTE_OPENINGS + 1] {
        let mut changed = value.clone();
        changed["pads"][0]["pad_stack"]["mounting_paste_openings"] = serde_json::to_value(vec![window(0, 0); count]).unwrap();
        let error = read_saved(&serde_json::to_vec(&changed).unwrap()).unwrap_err();
        assert!(error.contains("2 to 64 openings"), "unexpected error for {count} openings: {error}");
    }
}

/// Each broken rule is reported by name instead of a generic pad failure.
#[test]
fn windowed_paste_openings_report_invalid_geometry() {
    let rounded = |radius| OffsetLand {
        geometry: LandGeometry { shape: PadShape::RoundedRectangle, corner_radius_nm: radius, ..window(0, 0).geometry },
        offset: Point { x_nm: -130_000, y_nm: 0 },
    };
    let polygon = OffsetLand {
        geometry: LandGeometry {
            shape: PadShape::Polygon {
                points: [(-50_000, -50_000), (50_000, -50_000), (0, 50_000)].map(|(x_nm, y_nm)| Point { x_nm, y_nm }).into(),
                stroke_nm: 0,
            },
            ..window(0, 0).geometry
        },
        offset: Point { x_nm: 130_000, y_nm: 0 },
    };
    let mut zero = window(130_000, 0);
    zero.geometry.height_nm = 0;
    let cases: Vec<(PadStack, &str)> = vec![
        (PadStack { mounting_paste_openings: vec![window(0, 0)], ..PadStack::default() }, "2 to 64"),
        (PadStack { mounting_paste_openings: vec![window(0, 0); MAX_PASTE_OPENINGS + 1], ..PadStack::default() }, "2 to 64"),
        (PadStack { mounting_paste_openings: vec![window(0, 0), window(100_000, 0)], ..PadStack::default() }, "overlap or touch"),
        (PadStack { mounting_paste_openings: vec![window(-100_000, 0), window(100_000, 0)], ..PadStack::default() }, "overlap or touch"),
        (PadStack { mounting_paste_openings: vec![window(-130_000, 0), window(250_000, 0)], ..PadStack::default() }, "beyond the pad"),
        (PadStack { mounting_paste_openings: vec![window(-130_000, 0), zero], ..PadStack::default() }, "positive size"),
        (PadStack { mounting_paste_openings: vec![rounded(0), window(130_000, 0)], ..PadStack::default() }, "corner radius"),
        (PadStack { mounting_paste_openings: vec![window(-130_000, 0), polygon], ..PadStack::default() }, "rectangle, rounded rectangle"),
        (
            PadStack { mounting_paste: Some(LayerFeature::Shape { land: window(0, 0) }), mounting_paste_openings: windows(), ..PadStack::default() },
            "not both",
        ),
        (
            PadStack {
                copper: vec![CopperOverride { layer: CopperSelector::Mounting, feature: LayerFeature::Omitted }],
                mounting_paste_openings: windows(),
                ..PadStack::default()
            },
            "copper land on the same face",
        ),
    ];
    for (stack, expected) in cases {
        let mut definition = windowed_resistor();
        definition.pads[0].pad_stack = Some(Box::new(stack));
        let error = definition.validate().unwrap_err();
        assert!(error.starts_with("pad 1 paste openings: ") && error.contains(expected), "expected {expected:?}, got {error}");
        assert!(!definition.pads[0].valid());
    }
    let mut valid = windowed_resistor();
    valid.pads[0].pad_stack = Some(Box::new(PadStack { mounting_paste_openings: vec![rounded(50_000), window(130_000, 0)], ..PadStack::default() }));
    valid.validate().unwrap();
}

/// A reference land with an out-of-range width is reported as a validation error before it is
/// placed, so negating `i64::MIN` cannot overflow.
#[test]
fn windowed_paste_openings_reject_an_invalid_reference_land_without_overflow() {
    let mut definition = windowed_resistor();
    definition.pads[0].width_nm = i64::MIN;
    let pad = &definition.pads[0];
    let stack = pad.pad_stack.as_deref().unwrap();
    let error = stack.validate_paste_openings(pad).unwrap_err();
    assert!(error.contains("copper land with a positive size"), "unexpected error: {error}");
    assert!(!pad.valid());
}

/// A component-side pad has no opposite-face copper, so opposite-face windows are refused even
/// though they would fit on the mounting land. The same windows on the mounting face pass.
#[test]
fn windowed_paste_openings_reject_opposite_face_on_component_side_pad() {
    let mut definition = windowed_resistor();
    assert_eq!(definition.pads[0].copper, CopperBinding::ComponentSide);
    definition.pads[0].pad_stack = Some(Box::new(PadStack { opposite_paste_openings: windows(), ..PadStack::default() }));
    let error = definition.validate().unwrap_err();
    assert!(error.starts_with("pad 1 paste openings: ") && error.contains("no opposite-face copper"), "unexpected error: {error}");
    assert!(!definition.pads[0].valid());
    windowed_resistor().validate().unwrap();
}

/// A placed 2×2 window pattern flashes four openings on the mounting paste layer, adds no
/// copper and follows a flip to the bottom paste layer. The other pad keeps its single
/// derived opening, and a board-local single opening replaces the pattern with one flash.
#[test]
fn windowed_paste_exports_every_opening_and_follows_flips() {
    use crate::SET_FOOTPRINT_TRANSFORM;
    use crate::board::{setup::Side, track::tests::view};
    use serde_json::json;

    /// Count flashes made with the aperture whose definition ends in `shape`.
    fn flashes(gerber: &str, shape: &str) -> usize {
        let Some(code) = gerber.lines().find_map(|line| line.strip_prefix("%ADD")?.strip_suffix(&format!("{shape}*%")).map(str::to_owned)) else {
            return 0;
        };
        let select = format!("D{code}*");
        let mut selected = false;
        gerber
            .lines()
            .filter(|line| {
                if line.starts_with('D') {
                    selected = *line == select;
                }
                selected && line.ends_with("D03*")
            })
            .count()
    }
    let all_flashes = |gerber: &str| gerber.lines().filter(|line| line.ends_with("D03*")).count();
    const WINDOW: &str = "R,0.200000X0.200000";

    let (mut session, id, origin) = place_windowed(windowed_resistor());

    for bottom in [false, true] {
        if bottom {
            session
                .apply(
                    SET_FOOTPRINT_TRANSFORM,
                    &json!({"footprint":id,"x_nm":origin.x_nm,"y_nm":origin.y_nm,"rotation":90,
                    "side":"back","expected_revision":session.revision()}),
                )
                .unwrap();
        }
        let pad = view(&session).footprint(&id).unwrap().pads.into_iter().find(|pad| pad.number == "1").unwrap();
        let (mounting, other) = if bottom { (Side::Back, Side::Front) } else { (Side::Front, Side::Back) };
        assert_eq!(pad.paste_openings(mounting).len(), 4);
        assert!(pad.paste_openings(other).is_empty());
        assert_eq!(pad.aperture_override(mounting, true), Some(None));

        let output = view(&session).fabrication_outputs().unwrap();
        let file = |suffix: &str| output.iter().find(|file| file.name.ends_with(suffix)).unwrap().contents.clone();
        let (mounting_paste, other_paste, mounting_copper) =
            if bottom { ("-Paste_Bottom.gbr", "-Paste_Top.gbr", "-Bottom.gbr") } else { ("-Paste_Top.gbr", "-Paste_Bottom.gbr", "-Top.gbr") };
        let paste = file(mounting_paste);
        assert_eq!(flashes(&paste, WINDOW), 4);
        // Four windows plus pad 2's single derived opening; pad 1 has no full-land opening.
        assert_eq!(all_flashes(&paste), 5);
        assert_eq!(flashes(&file(other_paste), WINDOW), 0);
        assert_eq!(flashes(&file(mounting_copper), WINDOW), 0);
        assert_eq!(flashes(&file(if bottom { "-Mask_Bottom.gbr" } else { "-Mask_Top.gbr" }), WINDOW), 0);
    }

    let mut properties = view(&session).pad_properties(&id, "1").unwrap().effective.clone();
    properties.pad_stack = Some(Box::new(PadStack { mounting_paste: Some(LayerFeature::Shape { land: window(0, 0) }), ..PadStack::default() }));
    session.apply(SET_PAD_PROPERTIES, &json!({"footprint":id,"pad":"1","properties":properties,"expected_revision":session.revision()})).unwrap();
    let output = view(&session).fabrication_outputs().unwrap();
    let paste = &output.iter().find(|file| file.name.ends_with("-Paste_Bottom.gbr")).unwrap().contents;
    assert_eq!(flashes(paste, WINDOW), 1);
    assert_eq!(all_flashes(paste), 2);
}

/// Publish `definition` as a one-footprint library, then place it for a resistor on an
/// outlined two-layer board at (10, 10) mm. Returns the session, placement ID and position.
pub(crate) fn place_windowed(mut definition: crate::board::definition::FootprintDefinition) -> (crate::Session, String, Point) {
    use crate::board::{definition::write_saved, drc::tests::outline, track::tests::view};
    use crate::{ASSIGN_FOOTPRINT, INITIALIZE_BOARD_SETUP, PLACE_ASSIGNED_FOOTPRINT, PLACE_RESISTOR, Session};
    use serde_json::json;

    definition.library = "original-windowed".into();
    definition.id = "windowed-0402".into();
    definition.revision = 1;
    let file = write_saved(&definition).unwrap();
    let manifest = json!({"format":crate::library::LIBRARY_FORMAT,"id":definition.library,"name":"Windowed paste","license":definition.license});
    let mut session = Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    session
        .execute(
            "library.load_source",
            &json!({"source":"windowed-fixture","documents":{
                "library.json":manifest.to_string(),
                "footprints/windowed-0402.json":String::from_utf8(file).unwrap()
            }}),
        )
        .unwrap();
    session.apply(INITIALIZE_BOARD_SETUP, &json!({"copper_layers":2,"expected_revision":session.revision()})).unwrap();
    session.apply(PLACE_RESISTOR, &json!({"x_nm":0,"y_nm":0,"expected_revision":session.revision()})).unwrap();
    let component = session.project().unwrap().components().next().unwrap().id();
    session
        .apply(
            ASSIGN_FOOTPRINT,
            &json!({"component":component,"library":definition.library,"definition":definition.id,
            "definition_revision":1,"mapping":{"1":"1","2":"2"},"expected_revision":session.revision()}),
        )
        .unwrap();
    session
        .apply(PLACE_ASSIGNED_FOOTPRINT, &json!({"component":component,"x_nm":10_000_000,"y_nm":10_000_000,"expected_revision":session.revision()}))
        .unwrap();
    outline(&mut session);
    let placement = view(&session).footprints().next().unwrap();
    let (id, origin) = (placement.id, placement.position);
    (session, id, origin)
}

/// A window list stored only in a board-local pad override needs board format 67. The library
/// footprint keeps its own format, the board reopens byte for byte, and a board without such an
/// override keeps its earlier format. An older board header carrying the list is refused, and so
/// is format 67 without one. Adding via protection raises the board to format 68 and clearing it
/// returns to 67.
#[test]
fn board_local_windowed_paste_override_needs_board_format_67() {
    use crate::board::track::tests::view;
    use crate::persistence::{CURRENT_BOARD_FORMAT, decode_documents, encode_documents, test_board_path};
    use serde_json::{Value, json};
    const PAD_OVERRIDE_BOARD_FORMAT: &str = "pcbcraft-board/60";
    const LOCAL_NETS_BOARD_FORMAT: &str = "pcbcraft-board/66";
    const WINDOWED_PASTE_BOARD_FORMAT: &str = "pcbcraft-board/67";
    const VIA_PROTECTION_BOARD_FORMAT: &str = "pcbcraft-board/68";

    /// Save the session and return the documents with the parsed board document and its path.
    fn save(session: &crate::Session) -> (crate::persistence::Documents, String, Value) {
        let documents = encode_documents(session.snapshot().unwrap()).unwrap();
        let path = test_board_path(&documents);
        let board = serde_json::from_slice(&documents[&path]).unwrap();
        (documents, path, board)
    }

    let mut session = crate::Session::default();
    session.apply("project.new", &json!({"create_board":true})).unwrap();
    for (command, mut params) in [
        (crate::PLACE_RESISTOR, json!({"x_nm":0,"y_nm":0})),
        (crate::INITIALIZE_BOARD_SETUP, json!({"copper_layers":2})),
        (
            crate::PLACE_FOOTPRINT,
            json!({"symbol":"symbol-2","definition":"resistor-0402","mapping":{"1":"1","2":"2"},"x_nm":10_000_000,"y_nm":10_000_000}),
        ),
    ] {
        params["expected_revision"] = json!(session.revision());
        session.apply(command, &params).unwrap();
    }
    let (plain, _, board) = save(&session);
    assert_eq!(board["format"], CURRENT_BOARD_FORMAT);

    let id = view(&session).footprints().next().unwrap().id;
    let default = view(&session).pad_properties(&id, "1").unwrap().default.clone();
    assert!(!default.has_paste_openings());
    let mut windowed = default.clone();
    windowed.pad_stack = Some(Box::new(PadStack { mounting_paste_openings: windows(), ..PadStack::default() }));
    session.apply(SET_PAD_PROPERTIES, &json!({"footprint":id,"pad":"1","properties":windowed,"expected_revision":session.revision()})).unwrap();
    let (saved, path, board) = save(&session);
    assert_eq!(board["format"], WINDOWED_PASTE_BOARD_FORMAT);
    assert_eq!(String::from_utf8_lossy(&saved[&path]).matches("\"mounting_paste_openings\"").count(), 1);
    // Only the board changes; the pinned library footprint keeps its own format and bytes.
    for (name, bytes) in &plain {
        if name.starts_with("library/footprints/") {
            assert_eq!(saved.get(name), Some(bytes), "{name}");
        }
    }
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(encode_documents(reopened.clone()).unwrap(), saved);
    let mut session = crate::Session::default();
    session.open_snapshot(reopened);
    assert_eq!(view(&session).pad_properties(&id, "1").unwrap().effective, &windowed);
    let pad = view(&session).footprint(&id).unwrap().pads.into_iter().find(|pad| pad.number == "1").unwrap();
    assert_eq!(pad.paste_openings(crate::board::setup::Side::Front).len(), 4);

    // Via protection needs board format 68 alongside the windows; clearing it returns to 67.
    let target = session.project().unwrap().board_target().unwrap().board;
    let protect = |session: &mut crate::Session, protection: Value| {
        let params = json!({"board":target,"board_default":true,"protection":protection,"expected_revision":session.revision()});
        session.apply(crate::SET_VIA_PROTECTION, &params).unwrap();
    };
    protect(&mut session, json!("tented"));
    let (protected, protected_path, protected_board) = save(&session);
    assert_eq!(protected_board["format"], VIA_PROTECTION_BOARD_FORMAT);
    assert_eq!(encode_documents(decode_documents(&protected).unwrap()).unwrap(), protected);
    let mut lowered = protected.clone();
    let protected_text = String::from_utf8(protected[&protected_path].clone()).unwrap();
    lowered.insert(protected_path, protected_text.replacen(VIA_PROTECTION_BOARD_FORMAT, WINDOWED_PASTE_BOARD_FORMAT, 1).into_bytes());
    assert!(decode_documents(&lowered).unwrap_err().contains("format 68"));
    protect(&mut session, Value::Null);
    assert_eq!(save(&session).0, saved, "clearing the protection restores the windowed board's bytes");

    let text = String::from_utf8(saved[&path].clone()).unwrap();
    for older in [LOCAL_NETS_BOARD_FORMAT, PAD_OVERRIDE_BOARD_FORMAT] {
        let mut changed = saved.clone();
        changed.insert(path.clone(), text.replacen(board["format"].as_str().unwrap(), older, 1).into_bytes());
        let error = decode_documents(&changed).unwrap_err();
        assert!(error.contains("require board format 67"), "unexpected error for {older}: {error}");
    }

    // Removing the list keeps the sparse override in board format 60, and format 67 alone is refused.
    let mut single = default.clone();
    single.pad_stack = Some(Box::new(PadStack { mounting_paste: Some(LayerFeature::Shape { land: window(0, 0) }), ..PadStack::default() }));
    session.apply(SET_PAD_PROPERTIES, &json!({"footprint":id,"pad":"1","properties":single,"expected_revision":session.revision()})).unwrap();
    let (unwindowed, path, board) = save(&session);
    assert_eq!(board["format"], PAD_OVERRIDE_BOARD_FORMAT);
    let mut raised = unwindowed.clone();
    let text = String::from_utf8(unwindowed[&path].clone()).unwrap();
    raised.insert(path, text.replacen(PAD_OVERRIDE_BOARD_FORMAT, WINDOWED_PASTE_BOARD_FORMAT, 1).into_bytes());
    assert!(decode_documents(&raised).unwrap_err().contains("format 67 requires one"));
}

/// Shared-command Gerber test proving `+50 um` mask expansion and `-50 um` paste expansion on a
/// placed pad via `pcb.set_pad_properties` (with `dry_run`, live apply, `pcb.export_fabrication`,
/// `edit.undo`/`edit.redo`, and format-69 persistence round-trip).
#[test]
fn shared_command_pad_process_gerber_mask_plus_50um_and_paste_minus_50um() {
    use crate::EXPORT_FABRICATION;
    use crate::board::{definition::basic_components, pad_process::Process, track::tests::view};
    use crate::persistence::{decode_documents, encode_documents};
    use serde_json::{Value, json};
    const VIA_PROTECTION_BOARD_FORMAT: &str = "pcbcraft-board/68";
    const APERTURE_RULES_BOARD_FORMAT: &str = "pcbcraft-board/69";

    let mut definition = basic_components("resistor-0402").unwrap().as_ref().clone();
    for pad in &mut definition.pads {
        pad.shape = PadShape::Rectangle;
        pad.width_nm = 1_000_000;
        pad.height_nm = 1_000_000;
        pad.corner_radius_nm = 0;
        pad.process = None;
    }
    let (mut session, footprint_id, _) = place_windowed(definition);
    let fab_file = |session: &mut crate::Session, suffix: &str| -> String {
        let exported = session.execute(EXPORT_FABRICATION, &json!({})).unwrap();
        let files = exported["fabrication"]["files"].as_array().unwrap();
        files
            .iter()
            .find(|file| file["name"].as_str().is_some_and(|name| name.ends_with(suffix)))
            .unwrap_or_else(|| panic!("missing fabrication file ending in {suffix}"))["contents"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    // Baseline: both pads use nominal 1.000000 x 1.000000 mm mask and paste apertures.
    let baseline_mask = fab_file(&mut session, "-Mask_Top.gbr");
    let baseline_paste = fab_file(&mut session, "-Paste_Top.gbr");
    assert!(baseline_mask.contains("1.000000X1.000000"), "{baseline_mask}");
    assert!(baseline_paste.contains("1.000000X1.000000"), "{baseline_paste}");

    let mut edited = view(&session).pad_properties(&footprint_id, "1").unwrap().effective.clone();
    edited.process = Some(Process { mask_margin_nm: Some(50_000), paste_margin_nm: Some(-50_000), ..Process::default() });

    // Dry run previews the document change without advancing revision or mutating state.
    let before_docs = encode_documents(session.snapshot().unwrap()).unwrap();
    let rev_before = session.revision();
    let dry = session
        .execute(SET_PAD_PROPERTIES, &json!({"footprint":footprint_id,"pad":"1","properties":edited,"expected_revision":rev_before,"dry_run":true}))
        .unwrap();
    assert_eq!(dry["provisional"], true);
    assert!(!dry["changes"].as_array().unwrap().is_empty());
    assert_eq!(session.revision(), rev_before);
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before_docs);

    // Live apply through the shared command updates Gerber mask (+50 um/side -> 1.100000 mm)
    // and paste (-50 um/side -> 0.900000 mm) apertures while pad "2" stays 1.000000 mm.
    session.execute(SET_PAD_PROPERTIES, &json!({"footprint":footprint_id,"pad":"1","properties":edited,"expected_revision":rev_before})).unwrap();
    let mask_after = fab_file(&mut session, "-Mask_Top.gbr");
    let paste_after = fab_file(&mut session, "-Paste_Top.gbr");
    let placed_pad = &view(&session).footprints().next().unwrap().pads[0];
    assert_eq!(
        placed_pad.aperture_override(crate::board::setup::Side::Front, false).flatten().unwrap().size_nm,
        (1_100_000, 1_100_000),
        "+50 um/edge mask expansion on 1.0 mm pad must resolve to 1.1 mm"
    );
    assert_eq!(
        placed_pad.aperture_override(crate::board::setup::Side::Front, true).flatten().unwrap().size_nm,
        (900_000, 900_000),
        "-50 um/edge paste contraction on 1.0 mm pad must resolve to 0.9 mm"
    );
    // Outward +50 um offset of a sharp 1.0 mm square emits a RoundRect macro with 0.100000 mm
    // corner stroke around [-0.500000, +0.500000] (1.100000 mm overall); -50 um paste emits 0.900000X0.900000.
    assert!(mask_after.contains("0.100000,-0.500000,0.500000,0.500000,0.500000"), "expected +50 um/edge mask aperture in:\n{mask_after}");
    assert!(mask_after.contains("1.000000X1.000000"), "pad 2 should remain nominal in:\n{mask_after}");
    assert!(paste_after.contains("0.900000X0.900000"), "expected -50 um/edge paste aperture in:\n{paste_after}");
    assert!(paste_after.contains("1.000000X1.000000"), "pad 2 should remain nominal in:\n{paste_after}");

    // Format-69 persistence round-trip and downgrade refusal.
    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    let path = saved.keys().find(|name| name.starts_with("boards/") && name.ends_with(".json")).unwrap().clone();
    let board_json: Value = serde_json::from_slice(&saved[&path]).unwrap();
    assert_eq!(board_json["format"], APERTURE_RULES_BOARD_FORMAT);
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(encode_documents(reopened).unwrap(), saved);
    let mut lowered = saved.clone();
    let text = String::from_utf8(saved[&path].clone()).unwrap();
    lowered.insert(path, text.replacen(APERTURE_RULES_BOARD_FORMAT, VIA_PROTECTION_BOARD_FORMAT, 1).into_bytes());
    assert!(decode_documents(&lowered).unwrap_err().contains("format 69"));

    // Undo and redo restore exact Gerber outputs.
    session.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(fab_file(&mut session, "-Mask_Top.gbr"), baseline_mask);
    assert_eq!(fab_file(&mut session, "-Paste_Top.gbr"), baseline_paste);
    session.apply("edit.redo", &json!({})).unwrap();
    assert_eq!(fab_file(&mut session, "-Mask_Top.gbr"), mask_after);
    assert_eq!(fab_file(&mut session, "-Paste_Top.gbr"), paste_after);
}

/// Board-level `pcb.set_aperture_rules` ("from rule" mode) is distinct from explicit `0 nm`,
/// independent per-side mounting/opposite overrides follow bottom placement flip and inherit
/// unset faces from board rules, and zone-setting changes on placed pads remain refused.
#[test]
fn per_side_pad_process_and_board_aperture_rules_distinguish_from_rule_from_zero() {
    use crate::board::{
        definition::{CopperBinding, basic_components},
        pad_process::{Connection, Process},
        track::tests::view,
    };
    use crate::persistence::{decode_documents, encode_documents};
    use crate::{EXPORT_FABRICATION, SET_APERTURE_RULES, SET_FOOTPRINT_TRANSFORM};
    use serde_json::{Value, json};
    const APERTURE_RULES_BOARD_FORMAT: &str = "pcbcraft-board/69";

    // 1. SMD board: prove board-rule (+60 um mask, -30 um paste) differs from explicit 0 nm.
    let mut smd = basic_components("resistor-0402").unwrap().as_ref().clone();
    smd.format = crate::board::definition::CURRENT_FORMAT.into();
    for pad in &mut smd.pads {
        pad.shape = PadShape::Rectangle;
        pad.width_nm = 1_000_000;
        pad.height_nm = 1_000_000;
        pad.corner_radius_nm = 0;
        pad.process = Some(Process { zone_connection: Some(Connection::Solid), ..Process::default() });
    }
    let (mut session, footprint_id, _) = place_windowed(smd);
    let fab_file = |session: &mut crate::Session, suffix: &str| -> String {
        let exported = session.execute(EXPORT_FABRICATION, &json!({})).unwrap();
        let files = exported["fabrication"]["files"].as_array().unwrap();
        files.iter().find(|file| file["name"].as_str().is_some_and(|name| name.ends_with(suffix))).unwrap()["contents"].as_str().unwrap().to_owned()
    };

    // Dry-run board aperture rules first.
    let rev = session.revision();
    let dry = session
        .execute(SET_APERTURE_RULES, &json!({"expected_revision":rev,"rules":{"mask_margin_nm":60_000,"paste_margin_nm":-30_000},"dry_run":true}))
        .unwrap();
    assert_eq!(dry["provisional"], true);
    assert_eq!(session.revision(), rev);

    // Live apply board aperture rules.
    session.execute(SET_APERTURE_RULES, &json!({"expected_revision":rev,"rules":{"mask_margin_nm":60_000,"paste_margin_nm":-30_000}})).unwrap();
    assert_eq!(session.inspect()["project"]["boards"][0]["aperture_rules"]["mask_margin_nm"], 60_000);
    assert_eq!(session.inspect()["project"]["boards"][0]["aperture_rules"]["paste_margin_nm"], -30_000);

    // Set pad "1" to explicit 0 nm while keeping its inherited zone_connection; pad "2" stays from-rule.
    let mut pad1_zero = view(&session).pad_properties(&footprint_id, "1").unwrap().effective.clone();
    pad1_zero.process =
        Some(Process { zone_connection: Some(Connection::Solid), mask_margin_nm: Some(0), paste_margin_nm: Some(0), ..Process::default() });
    session
        .execute(SET_PAD_PROPERTIES, &json!({"footprint":footprint_id,"pad":"1","properties":pad1_zero,"expected_revision":session.revision()}))
        .unwrap();

    let mask = fab_file(&mut session, "-Mask_Top.gbr");
    let paste = fab_file(&mut session, "-Paste_Top.gbr");
    // Pad 2 (from rule): +60 um/edge -> 1.120000 mm RoundRect mask (0.120000 stroke on ±0.5 mm), -30 um/edge -> 0.940000 mm paste.
    // Pad 1 (explicit 0 nm): exact 1.000000 mm mask and paste.
    let placed_pads = &view(&session).footprints().next().unwrap().pads;
    assert_eq!(placed_pads[1].aperture_override(crate::board::setup::Side::Front, false).flatten().unwrap().size_nm, (1_120_000, 1_120_000));
    assert_eq!(placed_pads[1].aperture_override(crate::board::setup::Side::Front, true).flatten().unwrap().size_nm, (940_000, 940_000));
    assert!(placed_pads[0].aperture_override(crate::board::setup::Side::Front, false).is_none());
    assert!(placed_pads[0].aperture_override(crate::board::setup::Side::Front, true).is_none());
    assert!(mask.contains("0.120000,-0.500000,0.500000,0.500000,0.500000"), "from-rule pad should use +60 um board mask rule:\n{mask}");
    assert!(mask.contains("1.000000X1.000000"), "explicit 0 nm pad should override board mask rule:\n{mask}");
    assert!(paste.contains("0.940000X0.940000"), "from-rule pad should use -30 um board paste rule:\n{paste}");
    assert!(paste.contains("1.000000X1.000000"), "explicit 0 nm pad should override board paste rule:\n{paste}");

    // Changing zone settings on a placed pad is still refused.
    let mut bad_zone = pad1_zero.clone();
    bad_zone.process.as_mut().unwrap().zone_connection = Some(Connection::None);
    assert!(
        session
            .execute(SET_PAD_PROPERTIES, &json!({"footprint":footprint_id,"pad":"1","properties":bad_zone,"expected_revision":session.revision()}))
            .is_err()
    );

    // Clearing aperture rules and pad override restores earlier board format cleanly.
    session
        .execute(SET_PAD_PROPERTIES, &json!({"footprint":footprint_id,"pad":"1","properties":null,"expected_revision":session.revision()}))
        .unwrap();
    session.execute(SET_APERTURE_RULES, &json!({"expected_revision":session.revision(),"rules":null})).unwrap();
    let cleared = encode_documents(session.snapshot().unwrap()).unwrap();
    let path = cleared.keys().find(|name| name.starts_with("boards/") && name.ends_with(".json")).unwrap().clone();
    let board_json: Value = serde_json::from_slice(&cleared[&path]).unwrap();
    assert_ne!(board_json["format"], APERTURE_RULES_BOARD_FORMAT);
    assert_eq!(encode_documents(decode_documents(&cleared).unwrap()).unwrap(), cleared);

    // 2. Through-hole board: prove independent mounting vs opposite mask expansion & bottom flip.
    let mut tht = basic_components("header-1x02-254").unwrap().as_ref().clone();
    for pad in &mut tht.pads {
        pad.shape = PadShape::Circle;
        pad.copper = CopperBinding::AllCopper;
        pad.width_nm = 1_500_000;
        pad.height_nm = 1_500_000;
        pad.drill_nm = Some(800_000);
        pad.process = None;
    }
    let (mut tht_session, tht_id, origin) = place_windowed(tht);
    tht_session.execute(SET_APERTURE_RULES, &json!({"expected_revision":tht_session.revision(),"rules":{"mask_margin_nm":60_000}})).unwrap();
    let mut per_side = view(&tht_session).pad_properties(&tht_id, "1").unwrap().effective.clone();
    per_side.process = Some(Process { mounting_mask_margin_nm: Some(50_000), opposite_mask_margin_nm: Some(120_000), ..Process::default() });
    tht_session
        .execute(SET_PAD_PROPERTIES, &json!({"footprint":tht_id,"pad":"1","properties":per_side,"expected_revision":tht_session.revision()}))
        .unwrap();

    // Top placement: mounting (+50 um -> 1.600000) on Mask_Top, opposite (+120 um -> 1.740000) on Mask_Bottom.
    let top_mask = fab_file(&mut tht_session, "-Mask_Top.gbr");
    let bot_mask = fab_file(&mut tht_session, "-Mask_Bottom.gbr");
    assert!(top_mask.contains("C,1.600000"), "mounting +50 um on Mask_Top:\n{top_mask}");
    assert!(bot_mask.contains("C,1.740000"), "opposite +120 um on Mask_Bottom:\n{bot_mask}");

    // Flip to back: mounting (+50 um -> 1.600000) moves to Mask_Bottom, opposite (+120 um -> 1.740000) to Mask_Top.
    tht_session
        .execute(
            SET_FOOTPRINT_TRANSFORM,
            &json!({"footprint":tht_id,"x_nm":origin.x_nm,"y_nm":origin.y_nm,"rotation":0,"side":"back","expected_revision":tht_session.revision()}),
        )
        .unwrap();
    let flipped_top = fab_file(&mut tht_session, "-Mask_Top.gbr");
    let flipped_bot = fab_file(&mut tht_session, "-Mask_Bottom.gbr");
    assert!(flipped_top.contains("C,1.740000"), "flipped opposite +120 um on Mask_Top:\n{flipped_top}");
    assert!(flipped_bot.contains("C,1.600000"), "flipped mounting +50 um on Mask_Bottom:\n{flipped_bot}");

    // Mounting explicit (+50 um) with opposite unset ("from rule") inherits board +60 um (1.620000) on opposite face.
    let mut mixed = view(&tht_session).pad_properties(&tht_id, "1").unwrap().effective.clone();
    mixed.process = Some(Process { mounting_mask_margin_nm: Some(50_000), opposite_mask_margin_nm: None, ..Process::default() });
    tht_session
        .execute(SET_PAD_PROPERTIES, &json!({"footprint":tht_id,"pad":"1","properties":mixed,"expected_revision":tht_session.revision()}))
        .unwrap();
    let mixed_top = fab_file(&mut tht_session, "-Mask_Top.gbr");
    let mixed_bot = fab_file(&mut tht_session, "-Mask_Bottom.gbr");
    assert!(mixed_bot.contains("C,1.600000"), "mounting explicit +50 um on Mask_Bottom:\n{mixed_bot}");
    assert!(mixed_top.contains("C,1.620000"), "opposite from-rule inherits +60 um on Mask_Top:\n{mixed_top}");
}

/// Legacy format 60..68 boards with `pad_overrides` (`process: None`) over a footprint pad's
/// `default.process` (mask/paste margins and zone settings) preserve those margins on reopen,
/// keep byte-exact format-60 round-trip, and accept geometry-only `set_pad_properties` edits
/// without failing the zone-settings guard.
#[test]
fn legacy_pad_override_inherits_default_process_on_reopen_and_edit() {
    use crate::board::{
        definition::basic_components,
        pad_process::{Connection, Process},
        setup::Side,
        track::tests::view,
    };
    use crate::persistence::{decode_documents, encode_documents};
    use crate::{EXPORT_FABRICATION, SET_APERTURE_RULES};
    use serde_json::{Value, json};
    const PAD_OVERRIDE_BOARD_FORMAT: &str = "pcbcraft-board/60";
    const APERTURE_RULES_BOARD_FORMAT: &str = "pcbcraft-board/69";

    let mut definition = basic_components("resistor-0402").unwrap().as_ref().clone();
    definition.format = crate::board::definition::CURRENT_FORMAT.into();
    for pad in &mut definition.pads {
        pad.shape = PadShape::Rectangle;
        pad.width_nm = 1_000_000;
        pad.height_nm = 1_000_000;
        pad.corner_radius_nm = 0;
        pad.process = Some(Process {
            zone_connection: Some(Connection::Solid),
            mask_margin_nm: Some(80_000),
            paste_margin_nm: Some(-40_000),
            ..Process::default()
        });
    }
    let (mut session, footprint_id, _) = place_windowed(definition);

    // Geometry-only edit from an existing MCP caller that omits `process` (`None`) on a pad
    // whose footprint default has both zone_connection and mask/paste margins.
    let mut legacy_geom = view(&session).pad_properties(&footprint_id, "1").unwrap().default.clone();
    legacy_geom.width_nm = 1_200_000;
    legacy_geom.process = None;
    session
        .execute(SET_PAD_PROPERTIES, &json!({"footprint":footprint_id,"pad":"1","properties":legacy_geom,"expected_revision":session.revision()}))
        .unwrap();

    // Saved board stays format 60 with `pad_overrides["1"].process` absent, and round-trips byte-exact.
    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    let path = saved.keys().find(|name| name.starts_with("boards/") && name.ends_with(".json")).unwrap().clone();
    let board_json: Value = serde_json::from_slice(&saved[&path]).unwrap();
    assert_eq!(board_json["format"], PAD_OVERRIDE_BOARD_FORMAT);
    assert!(board_json["footprints"][0]["pad_overrides"]["1"].get("process").is_none());

    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(encode_documents(reopened.clone()).unwrap(), saved);

    // Reopened legacy board still inherits pad 1's +80 um mask and -40 um paste from `default.process`.
    let reopened_view = reopened.board_view(reopened.board_target().unwrap()).unwrap();
    let reopened_props = reopened_view.pad_properties(&footprint_id, "1").unwrap();
    assert_eq!(reopened_props.effective_process(), reopened_props.default.process);
    assert_eq!(reopened_props.editable().process, reopened_props.default.process);
    let pad1 = &reopened_view.footprints().next().unwrap().pads[0];
    assert_eq!(pad1.aperture_override(Side::Front, false).flatten().unwrap().size_nm, (1_360_000, 1_160_000));
    assert_eq!(pad1.aperture_override(Side::Front, true).flatten().unwrap().size_nm, (1_120_000, 920_000));

    // Upgrading the board to format 69 via `pcb.set_aperture_rules` does not drop pad 1's inherited
    // footprint-pad margins, and editing geometry again via `process: None` succeeds.
    session.execute(SET_APERTURE_RULES, &json!({"expected_revision":session.revision(),"rules":{"mask_margin_nm":20_000}})).unwrap();
    let upgraded = encode_documents(session.snapshot().unwrap()).unwrap();
    let upgraded_json: Value = serde_json::from_slice(&upgraded[&path]).unwrap();
    assert_eq!(upgraded_json["format"], APERTURE_RULES_BOARD_FORMAT);
    let pad1_after_rules = &view(&session).footprints().next().unwrap().pads[0];
    assert_eq!(pad1_after_rules.aperture_override(Side::Front, false).flatten().unwrap().size_nm, (1_360_000, 1_160_000));

    legacy_geom.height_nm = 1_100_000;
    session
        .execute(SET_PAD_PROPERTIES, &json!({"footprint":footprint_id,"pad":"1","properties":legacy_geom,"expected_revision":session.revision()}))
        .unwrap();
    let fab = session.execute(EXPORT_FABRICATION, &json!({})).unwrap();
    let paste = fab["fabrication"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["name"].as_str().is_some_and(|name| name.ends_with("-Paste_Top.gbr")))
        .unwrap()["contents"]
        .as_str()
        .unwrap();
    assert!(paste.contains("1.120000X1.020000"), "legacy override must keep -40 um default paste margin:\n{paste}");
}

/// Clearing a footprint pad's mask/paste-only `default.process` back to "From rule" persists in
/// format 69 (as `"process": {}`), survives save/reload without re-inheriting `default.process`,
/// and inherits board aperture rules cleanly.
#[test]
fn placed_pad_clears_footprint_mask_paste_default_back_to_from_rule_in_format_69() {
    use crate::board::{definition::basic_components, pad_process::Process, setup::Side, track::tests::view};
    use crate::persistence::{decode_documents, encode_documents};
    use crate::SET_APERTURE_RULES;
    use serde_json::{Value, json};
    const VIA_PROTECTION_BOARD_FORMAT: &str = "pcbcraft-board/68";
    const APERTURE_RULES_BOARD_FORMAT: &str = "pcbcraft-board/69";

    let mut definition = basic_components("resistor-0402").unwrap().as_ref().clone();
    definition.format = crate::board::definition::CURRENT_FORMAT.into();
    for pad in &mut definition.pads {
        pad.shape = PadShape::Rectangle;
        pad.width_nm = 1_000_000;
        pad.height_nm = 1_000_000;
        pad.corner_radius_nm = 0;
        pad.process = Some(Process { mask_margin_nm: Some(80_000), paste_margin_nm: Some(-40_000), ..Process::default() });
    }
    let (mut session, footprint_id, _) = place_windowed(definition);

    // Initially pad 1 uses its footprint pad's +80 um mask and -40 um paste margins.
    let initial_pad1 = &view(&session).footprints().next().unwrap().pads[0];
    assert_eq!(initial_pad1.aperture_override(Side::Front, false).flatten().unwrap().size_nm, (1_160_000, 1_160_000));
    assert_eq!(initial_pad1.aperture_override(Side::Front, true).flatten().unwrap().size_nm, (920_000, 920_000));

    // Clear pad 1 back to "From rule" using explicit empty `Process::default()` (`{}`).
    let mut cleared = view(&session).pad_properties(&footprint_id, "1").unwrap().editable();
    cleared.process = Some(Process::default());
    session
        .execute(SET_PAD_PROPERTIES, &json!({"footprint":footprint_id,"pad":"1","properties":cleared,"expected_revision":session.revision()}))
        .unwrap();

    // Pad 1 now resolves to nominal copper (0 nm built-in rule), while pad 2 keeps +80/-40 um.
    let pads_after = &view(&session).footprints().next().unwrap().pads;
    assert!(pads_after[0].aperture_override(Side::Front, false).is_none());
    assert!(pads_after[0].aperture_override(Side::Front, true).is_none());
    assert_eq!(pads_after[1].aperture_override(Side::Front, false).flatten().unwrap().size_nm, (1_160_000, 1_160_000));
    assert_eq!(view(&session).pad_properties(&footprint_id, "1").unwrap().effective_process(), None);

    // Persists in format 69 with `"process": {}`, refuses downgrade to 68, and survives reopen.
    let saved = encode_documents(session.snapshot().unwrap()).unwrap();
    let path = saved.keys().find(|name| name.starts_with("boards/") && name.ends_with(".json")).unwrap().clone();
    let board_json: Value = serde_json::from_slice(&saved[&path]).unwrap();
    assert_eq!(board_json["format"], APERTURE_RULES_BOARD_FORMAT);
    assert_eq!(board_json["footprints"][0]["pad_overrides"]["1"]["process"], json!({}));

    let mut lowered = saved.clone();
    let text = String::from_utf8(saved[&path].clone()).unwrap();
    lowered.insert(path.clone(), text.replacen(APERTURE_RULES_BOARD_FORMAT, VIA_PROTECTION_BOARD_FORMAT, 1).into_bytes());
    assert!(decode_documents(&lowered).unwrap_err().contains("format 69"));

    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(encode_documents(reopened.clone()).unwrap(), saved);
    let reopened_view = reopened.board_view(reopened.board_target().unwrap()).unwrap();
    assert_eq!(reopened_view.pad_properties(&footprint_id, "1").unwrap().effective_process(), None);
    let reopened_pad1 = &reopened_view.footprints().next().unwrap().pads[0];
    assert!(reopened_pad1.aperture_override(Side::Front, false).is_none());
    assert!(reopened_pad1.aperture_override(Side::Front, true).is_none());

    // Setting board aperture rules now applies to cleared pad 1, while pad 2 keeps its +80/-40 um.
    session
        .execute(SET_APERTURE_RULES, &json!({"expected_revision":session.revision(),"rules":{"mask_margin_nm":30_000,"paste_margin_nm":-10_000}}))
        .unwrap();
    let pads_with_rules = &view(&session).footprints().next().unwrap().pads;
    assert_eq!(pads_with_rules[0].aperture_override(Side::Front, false).flatten().unwrap().size_nm, (1_060_000, 1_060_000));
    assert_eq!(pads_with_rules[0].aperture_override(Side::Front, true).flatten().unwrap().size_nm, (980_000, 980_000));
    assert_eq!(pads_with_rules[1].aperture_override(Side::Front, false).flatten().unwrap().size_nm, (1_160_000, 1_160_000));
}
