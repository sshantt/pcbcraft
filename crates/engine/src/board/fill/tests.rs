use super::*;
use crate::{
    Session,
    board::{
        track::tests::{copper_layers, routed_fixture, view},
        zones::{ADD_ZONE, Options},
    },
};
use serde_json::json;

#[test]
fn resolved_copper_keeps_the_ring_hole_when_filling_and_checking_island_contacts() {
    let material = Arc::new(Regions::circular_ring([0, 0], 2_000_000.0, 500_000.0).unwrap());
    let at = Point { x_nm: 0, y_nm: 0 };
    let object = Object {
        name: "ring pad".into(),
        kind: ObjectKind::Pad,
        contour: Contour::from_regions(material.clone(), at),
        at,
        layers: Vec::new(),
        intended_nets: Vec::new(),
        island: 0,
        net: None,
        mechanical: false,
        local_clearance_nm: 0,
    };
    assert_eq!(region(&object.contour, 0).unwrap(), *material);
    let keepout = Keepout::physical(&object.contour, 200_000, &Memo::default()).unwrap();
    assert_eq!(keepout.region.contains([0, 0]).unwrap(), Some(false));
    assert_eq!(keepout.region.contains([1_400_000, 0]).unwrap(), Some(true));
    assert_eq!(keepout.region.contains([2_600_000, 0]).unwrap(), Some(true));

    let hole_island = Regions::circle([0, 0], 1_000_000).unwrap();
    let contacting_island = Regions::circle([2_000_000, 0], 1_000_000).unwrap();
    assert!(!island_contacts_copper(&hole_island, &object).unwrap());
    assert!(island_contacts_copper(&contacting_island, &object).unwrap());
}

#[test]
fn headless_refill_and_status_are_revision_checked_derived_results() {
    let mut s = fixture(Connection::Solid, 0);
    let target = view(&s).target;
    let revision = s.revision();
    let native = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    let pending = s.execute(super::INSPECT_FILL, &json!({"board":target.board})).unwrap();
    assert_eq!(pending["zone_fill"]["result"]["state"], "pending");
    let ready = s.execute(super::REFILL_ZONES, &json!({"board":target.board})).unwrap();
    assert_eq!(ready["zone_fill"]["result"]["state"], "ready");
    assert_eq!(ready["revision"], revision);
    assert_eq!(s.revision(), revision);
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), native);
}

#[test]
fn browser_worker_uses_the_native_source_codec_and_rejects_foreign_results() {
    let s = fixture(Connection::Solid, 0);
    let mut job = s.prepare_zone_fill(view(&s).target, false).unwrap();
    let request = job.worker_request().unwrap();
    let mut completed = Vec::new();
    let response = super::worker::execute_reporting(&request, &mut |count| completed.push(count));
    assert_eq!(completed, vec![1]);
    let filled = job.accept_worker_response(&response).unwrap().unwrap();
    assert!(view(&s).ratsnest_with_copper(&filled.copper).unwrap().lines.len() < 3);
    let mut wrong: serde_json::Value = serde_json::from_str(&response).unwrap();
    wrong["source"] = json!("another immutable source");
    let mut job = s.prepare_zone_fill(view(&s).target, true).unwrap();
    let _ = job.worker_request().unwrap();
    assert!(job.accept_worker_response(&wrong.to_string()).is_err());
    assert!(view(&s).filled_zones().is_none());
}

/// Native progress advances during the evaluation. Canceling from a progress callback
/// leaves the runtime slot empty and keeps authored bytes untouched.
#[test]
fn fill_job_reports_completed_zones_before_publishing() {
    let mut s = fixture(Connection::Solid, 0);
    let (target, points) = {
        let view = view(&s);
        let geometry = BoardGeometry::new(view);
        let pad = obstacles(view, &geometry).unwrap().into_iter().find(|o| o.pad && o.net == Some(view.zones()[0].net)).unwrap();
        (view.net_class_target_for_copper(&pad.object.name).unwrap().unwrap(), view.zones()[0].points.clone())
    };
    let layer = copper_layers(&s)[1];
    s.apply(ADD_ZONE, &json!({"target":target,"layer":layer,"points":points,"expected_revision":s.revision()})).unwrap();
    let board = view(&s).target;
    let mut job = s.prepare_zone_fill(board, false).unwrap();
    assert_eq!((job.progress().completed, job.progress().total), (0, 2));
    let cancel = job.cancellation();
    let mut progress = Vec::new();
    assert!(job.step_reporting(1, &mut |p| {
        progress.push((p.completed, p.total));
        cancel.store(true, std::sync::atomic::Ordering::Release);
    }));
    assert_eq!(progress, vec![(1, 2)]);
    assert!(job.take_result().unwrap().is_none());
    assert!(view(&s).filled_zones().is_none());

    let mut retry = s.prepare_zone_fill(board, false).unwrap();
    progress.clear();
    assert!(retry.step_reporting(1, &mut |p| progress.push((p.completed, p.total))));
    assert_eq!(progress, vec![(1, 2), (2, 2)]);
    assert_eq!(retry.take_result().unwrap().unwrap().zones.len(), 2);
}

#[test]
fn drc_uses_current_fill_and_stricter_diagnostics_do_not_replace_it() {
    let s = fixture(Connection::Solid, 0);
    let v = view(&s);
    let normal = v.check_design(v.effective_rules().values);
    assert_eq!(normal.counts.get(&super::super::drc::Kind::ZoneFillUnavailable).copied().unwrap_or(0), 0, "{normal:#?}");
    let before = v.filled_zones().unwrap().unwrap();
    let stricter = v.check_design(super::super::rules::Values { clearance_nm: 500_000, ..v.effective_rules().values });
    assert!(stricter.counts.get(&super::super::drc::Kind::Clearance).copied().unwrap_or(0) > 0);
    assert!(Arc::ptr_eq(&before, &v.filled_zones().unwrap().unwrap()));
}

#[test]
fn higher_priority_foreign_fill_reserves_the_larger_zone_clearance() {
    let mut s = fixture(Connection::Solid, 0);
    let (net, layer) = {
        let v = view(&s);
        (v.zones()[0].net, v.zones()[0].layer)
    };
    let geometry = BoardGeometry::new(view(&s));
    let other = obstacles(view(&s), &geometry).unwrap().into_iter().find(|o| o.pad && o.net.is_some() && o.net != Some(net)).unwrap();
    let target = view(&s).net_class_target_for_copper(&other.object.name).unwrap().unwrap();
    let points =
        [[8_000_000, 5_000_000], [16_000_000, 5_000_000], [16_000_000, 15_000_000], [8_000_000, 15_000_000]].map(|[x_nm, y_nm]| Point { x_nm, y_nm });
    s.apply(ADD_ZONE,&json!({"target":target,"layer":layer,"points":points,"options":Options{priority:1,connection:Connection::Solid,clearance_nm:Some(800_000),..Options::default()},"expected_revision":s.revision()})).unwrap();
    let result = compute(view(&s)).unwrap();
    assert_eq!(result.zones.len(), 2);
    for high in &result.zones[0].islands {
        for low in &result.zones[1].islands {
            assert!(clip(&low.region, &high.region.offset(800_000).unwrap(), Operation::Intersection).unwrap().is_empty());
        }
    }
}

/// Add authored intent through production commands to the accepted physical fixture.
pub(in crate::board) fn fixture(connection: Connection, min_area: u64) -> Session {
    let mut s = routed_fixture();
    super::super::drc::tests::outline(&mut s);
    let pad = {
        let v = view(&s);
        let line = v.ratsnest().unwrap().lines[0].clone();
        format!("{}:{}", line.from.footprint, line.from.pad.number.as_str())
    };
    let target = view(&s).net_class_target_for_copper(&pad).unwrap().unwrap();
    let layer = copper_layers(&s)[0];
    let points = [[-5_000_000, -5_000_000], [25_000_000, -5_000_000], [25_000_000, 35_000_000], [-5_000_000, 35_000_000]]
        .map(|[x_nm, y_nm]| Point { x_nm, y_nm });
    s.apply(ADD_ZONE,&json!({"layer":layer,"target":target,"points":points,"options":Options{connection,min_island_area_nm2:min_area,..Options::default()},"expected_revision":s.revision()})).unwrap();
    s
}

#[test]
fn solid_fill_obeys_foreign_clearance_and_joins_same_net_pads() {
    let s = fixture(Connection::Solid, 0);
    let v = view(&s);
    let before = v.ratsnest().unwrap().lines.len();
    let result = compute(v).unwrap();
    assert!(result.problems.is_empty(), "{:?}", result.problems);
    assert!(!result.zones[0].islands.is_empty());
    let geometry = BoardGeometry::new(v);
    let objects = obstacles(v, &geometry).unwrap();
    for island in &result.zones[0].islands {
        for other in objects.iter().filter(|o| o.net != Some(result.zones[0].net) && o.object.layers.contains(&result.zones[0].layer)) {
            assert!(
                clip(&island.region, &region(&other.object.contour, v.effective_rules().values.clearance_nm).unwrap(), Operation::Intersection)
                    .unwrap()
                    .is_empty(),
                "foreign clearance to {}",
                other.object.name
            );
        }
    }
    assert!(v.ratsnest_with_copper(&result.copper).unwrap().lines.len() < before);
}

/// A footprint can isolate its pads in a solid zone, and a pad can override that
/// connection mode while continuing to inherit the authored gap.
#[test]
fn pad_process_precedence_controls_solid_zone_contacts() {
    use super::super::{definition::USER_ARTWORK_FORMAT, pad_process};
    let source = fixture(Connection::Solid, 0);
    let board_view = view(&source);
    let net = board_view.zones()[0].net;
    let zone_layer = board_view.zones()[0].layer;
    let first = obstacles(board_view, &BoardGeometry::new(board_view))
        .unwrap()
        .into_iter()
        .find(|pad| pad.pad && pad.net == Some(net) && pad.object.layers.contains(&zone_layer))
        .unwrap();
    let (footprint, number) = first.object.name.split_once(':').unwrap();
    let footprint_id = footprint.strip_prefix("footprint-").unwrap().parse::<u64>().unwrap();
    let mut snapshot = source.snapshot().unwrap().as_ref().clone();
    let board = Arc::make_mut(&mut snapshot.board);
    let key = board.footprints().iter().find(|placed| placed.id == footprint_id).unwrap().key().unwrap();
    for definition in board.definitions.values_mut() {
        let definition = Arc::make_mut(definition);
        definition.format = USER_ARTWORK_FORMAT.into();
        definition.process =
            Some(Process { zone_connection: Some(pad_process::Connection::None), thermal_gap_nm: Some(650_000), ..Process::default() });
    }
    let isolated = snapshot.boards().next().unwrap();
    let isolated_fill = compute(isolated).unwrap();
    assert!(!isolated_fill.zones[0].islands.is_empty());
    let isolated_pads = obstacles(isolated, &BoardGeometry::new(isolated)).unwrap();
    let same_net = |pad: &&Obstacle| pad.pad && pad.net == Some(net) && pad.object.layers.contains(&zone_layer);
    assert!(isolated_pads.iter().filter(same_net).all(|pad| {
        isolated_fill.zones[0].islands.iter().all(|island| !intersects_copper(&island.region, &pad.object.contour, 650_000).unwrap())
    }));

    let board = Arc::make_mut(&mut snapshot.board);
    let definition = Arc::make_mut(board.definitions.get_mut(&key).unwrap());
    definition.pads.iter_mut().find(|pad| pad.number == number).unwrap().process =
        Some(Process { zone_connection: Some(pad_process::Connection::Solid), ..Process::default() });
    let packed = crate::persistence::encode_packed(Arc::new(snapshot)).unwrap();
    let reopened = crate::persistence::decode_packed(&packed).unwrap().project;
    let board_view = reopened.boards().next().unwrap();
    let filled = compute(board_view).unwrap();
    let islands = &filled.zones[0].islands;
    assert!(!islands.is_empty());
    let mut solid = 0;
    for pad in obstacles(board_view, &BoardGeometry::new(board_view))
        .unwrap()
        .into_iter()
        .filter(|pad| pad.pad && pad.net == Some(net) && pad.object.layers.contains(&zone_layer))
    {
        let (mode, gap, _) = pad.process.resolve(&board_view.zones()[0].options, pad.through_hole);
        assert_eq!(gap, 650_000);
        if mode == Connection::Solid {
            assert!(islands.iter().any(|island| intersects_copper(&island.region, &pad.object.contour, 0).unwrap()));
            solid += 1;
        } else {
            assert_eq!(mode, Connection::None);
            assert!(islands.iter().all(|island| !intersects_copper(&island.region, &pad.object.contour, gap).unwrap()));
        }
    }
    assert!(solid > 0);
}

#[test]
fn thermal_spokes_connect_and_no_connect_style_does_not() {
    let thermal = fixture(Connection::Thermal, 0);
    let v = view(&thermal);
    let filled = compute(v).unwrap();
    assert!(v.ratsnest_with_copper(&filled.copper).unwrap().lines.len() < v.ratsnest().unwrap().lines.len());
    let isolated = fixture(Connection::None, 0);
    let v = view(&isolated);
    let filled = compute(v).unwrap();
    assert_eq!(v.ratsnest_with_copper(&filled.copper).unwrap().lines.len(), v.ratsnest().unwrap().lines.len());
}

/// A contact-preserving move checks only direct pad, track and via contacts. Pour connectivity
/// is derived from a fill, so a move that takes the zone off pads it joined is accepted as one
/// edit, and the next refill shows the pads unjoined again.
#[test]
fn contact_preserving_move_leaves_pour_connectivity_to_refill() {
    let mut s = fixture(Connection::Solid, 0);
    let unfilled = view(&s).ratsnest().unwrap().lines.len();
    let refilled = |s: &Session| {
        let v = view(s);
        v.ratsnest_with_copper(&compute(v).unwrap().copper).unwrap().lines.len()
    };
    assert!(refilled(&s) < unfilled, "the pour joins same-net pads");
    let (board, zone) = (view(&s).target.board, view(&s).zones()[0].id);
    let revision = s.revision();
    // The pads sit at y = 2 mm; 30 mm up leaves the zone over none of them.
    let moved = s.apply(
        crate::board::movement::MOVE_ITEMS,
        &json!({"board":board,"items":{"zones":[zone]},"dx_nm":0,"dy_nm":30_000_000,"preserve_contacts":true,"expected_revision":revision}),
    );
    assert!(moved.is_ok(), "{moved:?}");
    assert_eq!(s.revision(), revision + 1);
    assert_eq!(refilled(&s), unfilled, "the refill no longer joins the pads");
}

#[test]
fn dropping_material_does_not_prove_connections_and_saved_intent_is_unchanged() {
    let s = fixture(Connection::Solid, 5_000_000_000_000_000);
    let before = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    let v = view(&s);
    let filled = compute(v).unwrap();
    assert!(filled.zones[0].islands.is_empty());
    assert!(filled.zones[0].dropped > 0);
    assert!(!filled.problems.is_empty());
    assert_eq!(v.ratsnest_with_copper(&filled.copper).unwrap().lines.len(), v.ratsnest().unwrap().lines.len());
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), before);
}

#[test]
fn a_completed_source_slot_updates_connectivity_without_a_document_edit() {
    let s = fixture(Connection::Solid, 0);
    let target = view(&s).target;
    let before = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    let unfilled = view(&s).ratsnest().unwrap().lines.len();
    let mut job = s.prepare_zone_fill(target, false).unwrap();
    assert!(view(&s).filled_zones().is_none());
    assert!(job.step(1));
    assert!(job.take_result().unwrap().is_some());
    assert!(view(&s).filled_zones().unwrap().is_ok());
    assert!(view(&s).ratsnest().unwrap().lines.len() < unfilled);
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), before);
}

#[test]
fn disposable_preview_reads_do_not_evict_the_live_source_slot() {
    let s = fixture(Connection::Solid, 0);
    let target = view(&s).target;
    let mut job = s.prepare_zone_fill(target, false).unwrap();
    let mut preview = s.snapshot().unwrap().as_ref().clone();
    Arc::make_mut(&mut preview.board).zones[0].options.priority += 1;
    assert!(preview.board_view(target).unwrap().filled_zones().is_none());
    assert!(job.step(1));
    let completed = job.take_result().unwrap().unwrap();
    assert!(Arc::ptr_eq(&view(&s).filled_zones().unwrap().unwrap(), &completed));
    assert!(preview.board_view(target).unwrap().filled_zones().is_none());
    assert!(Arc::ptr_eq(&view(&s).filled_zones().unwrap().unwrap(), &completed));
}

#[test]
fn cancellation_and_replaced_sources_never_publish_partial_or_current_copper() {
    let mut s = fixture(Connection::Solid, 0);
    let target = view(&s).target;
    let mut canceled = s.prepare_zone_fill(target, false).unwrap();
    canceled.cancellation().store(true, Ordering::Release);
    assert!(canceled.step(1));
    assert!(canceled.take_result().unwrap().is_none());
    assert!(view(&s).filled_zones().is_none());
    let mut old = s.prepare_zone_fill(target, false).unwrap();
    let zone = view(&s).zones()[0].id;
    s.apply(
        super::super::zones::SET_ZONE,
        &json!({"zone":zone,"options":Options{connection:Connection::None,..Options::default()},"expected_revision":s.revision()}),
    )
    .unwrap();
    let new = s.prepare_zone_fill(target, false).unwrap();
    assert!(!old.source().is_current(&s));
    assert!(new.source().is_current(&s));
    assert!(old.step(1));
    // A captured slot displaced by another source no longer yields even an obsolete fill.
    assert!(old.take_result().unwrap().is_none());
    assert!(view(&s).filled_zones().is_none());
}

/// A cold browser check prepares all analytic zone work in isolation, then resumes the
/// ordinary incremental checker with identical findings and request provenance.
#[test]
fn isolated_zone_diagnostics_agree_with_the_complete_checker() {
    let s = fixture(Connection::Thermal, 0);
    let params = json!({"clearance_nm":500_000});
    let mut job = s.design_check_job(&params).unwrap();
    let request = job.browser_zone_request().unwrap().unwrap();
    let response = super::worker::execute(&request);
    job.accept_browser_zones(&response).unwrap();
    assert!(view(&s).filled_zones().unwrap().is_ok());
    while !job.step(7) {}
    assert_eq!(json!(job.take_report().unwrap()), s.check_design(&params).unwrap());
}

/// Authored changes, Undo/Redo and native reopening all select geometry from their own
/// immutable source; a saved document never revives a cached fill from another state.
#[test]
fn edits_undo_redo_and_reopen_invalidate_derived_material() {
    let mut s = fixture(Connection::Solid, 0);
    let target = view(&s).target;
    let ready = s.execute(REFILL_ZONES, &json!({})).unwrap();
    assert_eq!(ready["zone_fill"]["result"]["state"], "ready");
    let connected = view(&s).ratsnest().unwrap().lines.len();
    let zone = view(&s).zones()[0].id;
    s.apply(
        super::super::zones::SET_ZONE,
        &json!({"zone":zone,"options":Options{connection:Connection::None,..Options::default()},"expected_revision":s.revision()}),
    )
    .unwrap();
    assert!(view(&s).filled_zones().is_none());
    s.execute(REFILL_ZONES, &json!({})).unwrap();
    let disconnected = view(&s).ratsnest().unwrap().lines.len();
    assert!(disconnected > connected);
    s.apply("edit.undo", &json!(null)).unwrap();
    assert!(view(&s).filled_zones().is_none());
    s.execute(REFILL_ZONES, &json!({})).unwrap();
    assert_eq!(view(&s).ratsnest().unwrap().lines.len(), connected);
    s.apply("edit.redo", &json!(null)).unwrap();
    assert!(view(&s).filled_zones().is_none());
    let docs = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    s.open_snapshot(crate::persistence::decode_documents(&docs).unwrap());
    assert!(view(&s).filled_zones().is_none());
    s.execute(REFILL_ZONES, &json!({"board":target.board})).unwrap();
    assert_eq!(view(&s).ratsnest().unwrap().lines.len(), disconnected);
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), docs);
}

/// Cancellation, altered worker zone ownership and malformed display indices cannot publish
/// apparently ready material even if the response repeats the right native-source fingerprint.
#[test]
fn worker_response_validation_and_cancellation_preserve_unavailable_state() {
    let s = fixture(Connection::Solid, 0);
    let target = view(&s).target;
    let mut job = s.prepare_zone_fill(target, true).unwrap();
    let request = job.worker_request().unwrap();
    let response = super::worker::execute(&request);
    let wire: serde_json::Value = serde_json::from_str(&response).unwrap();
    for field in ["identity", "mesh"] {
        let mut bad = wire.clone();
        if field == "identity" {
            bad["result"]["Ok"]["zones"][0]["net"] = json!(Uuid::from_u128(u128::MAX));
        } else {
            bad["result"]["Ok"]["zones"][0]["islands"][0]["mesh"]["triangles"][0] = json!([u32::MAX, u32::MAX, u32::MAX]);
        }
        let mut candidate = s.prepare_zone_fill(target, true).unwrap();
        candidate.worker_request().unwrap();
        assert!(candidate.accept_worker_response(&bad.to_string()).is_err());
        assert!(!view(&s).filled_zones().is_some_and(|r| r.is_ok()));
    }
    let mut canceled = s.prepare_zone_fill(target, true).unwrap();
    canceled.worker_request().unwrap();
    canceled.cancellation().store(true, Ordering::Release);
    assert!(canceled.accept_worker_response(&response).is_err());
    assert!(view(&s).filled_zones().is_none());
}

/// A foreign route across a plane splits actual physical material; moving that same route
/// clears the barrier and drops the newly satisfied airwire after refill. Native reopening
/// regenerates identical analytic islands without saving any derived copper.
#[test]
fn moving_a_track_and_refilling_updates_material_and_airwires_deterministically() {
    let mut s = fixture(Connection::Solid, 0);
    let layer = copper_layers(&s)[0];
    s.apply(crate::ADD_TRACKS,&json!({"layer":layer,"width_nm":250_000,"points":[{"x_nm":12_000_000,"y_nm":-10_000_000},{"x_nm":12_000_000,"y_nm":40_000_000}],"expected_revision":s.revision()})).unwrap();
    s.execute(REFILL_ZONES, &json!({})).unwrap();
    let split = view(&s).ratsnest().unwrap().lines.len();
    assert!(view(&s).filled_zones().unwrap().unwrap().zones[0].islands.len() >= 2);
    let track = view(&s).tracks()[0].id;
    s.apply(crate::MOVE_TRACKS, &json!({"tracks":[track],"dx_nm":30_000_000,"dy_nm":0,"expected_revision":s.revision()})).unwrap();
    assert!(view(&s).filled_zones().is_none());
    s.execute(REFILL_ZONES, &json!({})).unwrap();
    assert!(view(&s).ratsnest().unwrap().lines.len() < split);
    let original = view(&s).filled_zones().unwrap().unwrap();
    let profiles = original.zones[0].islands.iter().map(|island| island.region.worker_bytes().unwrap()).collect::<Vec<_>>();
    let docs = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    s.open_snapshot(crate::persistence::decode_documents(&docs).unwrap());
    s.execute(REFILL_ZONES, &json!({})).unwrap();
    let reopened = view(&s).filled_zones().unwrap().unwrap();
    assert_eq!(profiles, reopened.zones[0].islands.iter().map(|island| island.region.worker_bytes().unwrap()).collect::<Vec<_>>());
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), docs);
}

/// Terminal host failure is visible to every reader, while an obsolete source cannot mark
/// the replacement board unavailable or overwrite a successfully published result.
#[test]
fn host_failure_is_explicit_and_stale_failures_cannot_poison_new_work() {
    let mut s = fixture(Connection::Solid, 0);
    let old = s.prepare_zone_fill(view(&s).target, false).unwrap();
    assert!(s.fail_zone_fill(old.source(), "Worker could not load".into()));
    assert!(view(&s).filled_zones().unwrap().unwrap_err().contains("could not load"));
    let zone = view(&s).zones()[0].id;
    s.apply(
        super::super::zones::SET_ZONE,
        &json!({"zone":zone,"options":Options{connection:Connection::None,..Options::default()},"expected_revision":s.revision()}),
    )
    .unwrap();
    let current = s.prepare_zone_fill(view(&s).target, false).unwrap();
    assert!(!s.fail_zone_fill(old.source(), "late failure".into()));
    assert!(view(&s).filled_zones().is_none());
    s.execute(REFILL_ZONES, &json!({})).unwrap();
    assert!(!s.fail_zone_fill(current.source(), "late duplicate".into()));
    assert!(view(&s).filled_zones().unwrap().is_ok());
}

/// A new schematic merge does not rewrite the board's accepted net history. If current zone
/// intent bridges those formerly distinct nets, the physical short report must see that fill.
#[test]
fn fill_bridges_are_visible_to_accepted_net_short_diagnostics() {
    let mut s = fixture(Connection::Solid, 0);
    let zone = view(&s).zones()[0].id;
    let geometry = BoardGeometry::new(view(&s));
    let objects = obstacles(view(&s), &geometry).unwrap();
    let net = view(&s).zones()[0].net;
    let a = objects.iter().find(|o| o.pad && o.net == Some(net)).unwrap();
    let b = objects.iter().find(|o| o.pad && o.net.is_some() && o.net != Some(net)).unwrap();
    let terminals = |object: &Obstacle| {
        let (footprint, pad) = object.object.name.split_once(':').unwrap();
        let pad = super::super::Pad::parse(footprint, pad).unwrap();
        let (component, pin) = view(&s).project().board.component_pin_for(pad).unwrap();
        json!({"symbol":view(&s).project().all_symbols().find(|symbol|symbol.component_id()==format!("component-{component}")).unwrap().id(),"terminal":pin})
    };
    let (from, to) = (terminals(a), terminals(b));
    let address = a.object.name.clone();
    s.apply(crate::CONNECT_PINS, &json!({"from":from,"to":to,"expected_revision":s.revision()})).unwrap();
    let target = view(&s).net_class_target_for_copper(&address).unwrap().unwrap();
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone,"target":target,"expected_revision":s.revision()})).unwrap();
    let report = s.check_design(&json!({})).unwrap();
    assert!(report["counts"]["short"].as_u64().unwrap_or(0) > 0, "{report:#}");
    let mut job = s.design_check_job(&json!({})).unwrap();
    while !job.step(7) {}
    assert_eq!(json!(job.take_report().unwrap()), report);
}

/// Explicit removal persists across authored edits/checks while revoking previously captured
/// work; an explicit pour restores physical connections without changing saved intent/history.
#[test]
fn remove_pours_revokes_jobs_and_stays_unfilled_until_explicit_pour() {
    let mut s = fixture(Connection::Solid, 0);
    s.execute(REFILL_ZONES, &json!({})).unwrap();
    let connected = view(&s).ratsnest().unwrap().lines.len();
    let bytes = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    let revision = s.revision();
    let target = view(&s).target;
    let mut old = s.prepare_zone_fill(target, true).unwrap();
    let response = super::worker::execute(&old.worker_request().unwrap());
    let check = s.design_check_job(&json!({})).unwrap();
    let route = s.copper_preparation(target).unwrap();
    let result = s.execute(UNFILL_ZONES, &json!({})).unwrap();
    assert_eq!(result["zone_fill"]["result"]["state"], "unfilled");
    assert!(!old.source().is_current(&s));
    assert!(!check.source().is_current(&s));
    assert!(!route.source().is_current(&s));
    assert!(old.accept_worker_response(&response).is_err());
    old.step(1);
    assert!(old.take_result().unwrap().is_none());
    assert!(view(&s).filled_zones().is_none());
    assert!(view(&s).ratsnest().unwrap().lines.len() > connected);
    assert_eq!(s.revision(), revision);
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), bytes);
    let mut check = s.design_check_job(&json!({})).unwrap();
    assert!(check.browser_zone_request().is_none());
    while !check.step(7) {}
    let report = check.take_report().unwrap();
    assert!(report.counts.get(&super::super::drc::Kind::ZoneFillUnavailable).copied().unwrap_or(0) > 0);
    assert!(!view(&s).zone_fill_enabled());
    let zone = view(&s).zones()[0].id;
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone,"options":Options{priority:1,..Options::default()},"expected_revision":s.revision()}))
        .unwrap();
    assert!(s.prepare_zone_fill(target, false).is_err());
    assert!(s.execute(REFILL_ZONES, &json!({"board":Uuid::nil()})).is_err());
    assert!(!view(&s).zone_fill_enabled());
    let before = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    let revision = s.revision();
    assert_eq!(s.execute(REFILL_ZONES, &json!({})).unwrap()["zone_fill"]["result"]["state"], "ready");
    assert_eq!(view(&s).ratsnest().unwrap().lines.len(), connected);
    assert_eq!(s.revision(), revision);
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), before);
}

/// The explicit Pour copper command clips oversize zone intent to the board's authored edge
/// limit. A numeric boundary sample checks the 2 nm reserve beside the allowed inset.
#[test]
fn explicit_pour_respects_board_edge_clearance_after_removal() {
    let mut s = fixture(Connection::Solid, 0);
    let zone = view(&s).zones()[0].id;
    let points = [[-8_000_000, -8_000_000], [28_000_000, -8_000_000], [28_000_000, 38_000_000], [-8_000_000, 38_000_000]]
        .map(|[x_nm, y_nm]| Point { x_nm, y_nm });
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone,"points":points,"expected_revision":s.revision()})).unwrap();
    s.apply(crate::SET_RULES,&json!({"board":view(&s).target.board,"rules":super::super::rules::Values{edge_clearance_nm:600_000,..super::super::rules::Values::default()},"expected_revision":s.revision()})).unwrap();
    s.execute(UNFILL_ZONES, &json!({})).unwrap();
    s.execute(REFILL_ZONES, &json!({})).unwrap();
    let filled = view(&s).filled_zones().unwrap().unwrap();
    let inset = board_region(view(&s)).unwrap().offset(-600_000).unwrap();
    assert!(!filled.zones[0].islands.is_empty());
    for island in &filled.zones[0].islands {
        assert!(clip(&island.region, &inset, Operation::Difference).unwrap().is_empty());
    }
    let material = &filled.zones[0].islands[0].region;
    assert_eq!(material.contains([-4_400_001, 0]).unwrap(), Some(false));
    assert_eq!(material.contains([-4_399_997, 0]).unwrap(), Some(true));
}

/// Current part-group records and adopted assembly profiles survive pouring/removal and the
/// same native-document worker transport without becoming another connectivity graph.
#[test]
fn current_project_metadata_survives_pour_remove_and_worker_transport() {
    let mut s = fixture(Connection::Solid, 0);
    s.apply(crate::part_groups::CREATE, &json!({"name":"Power section","expected_revision":s.revision()})).unwrap();
    let group = s.project().unwrap().part_groups().groups[0].id;
    let part = s.project().unwrap().symbols()[0].component_id();
    s.apply(crate::part_groups::SET_GROUPS, &json!({"part_instance":part,"groups":[group],"expected_revision":s.revision()})).unwrap();
    let profile = crate::fresh_id().unwrap();
    s.apply(
        crate::SET_ASSEMBLY_PROFILE,
        &json!({"profile":profile,"content":{"revision":1,"name":"Assembly","provenance":{"kind":"authored"}},"expected_revision":s.revision()}),
    )
    .unwrap();
    let mut adoption = json!({"board":view(&s).target.board,"profile":profile,"revision":1,"expected_revision":s.revision()});
    let preview = s.execute(crate::PREVIEW_ASSEMBLY_PROFILE, &adoption).unwrap();
    adoption["acceptance"] = preview["acceptance"].clone();
    s.apply(crate::ADOPT_ASSEMBLY_PROFILE, &adoption).unwrap();
    let native = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    let revision = s.revision();
    s.execute(REFILL_ZONES, &json!({})).unwrap();
    s.execute(UNFILL_ZONES, &json!({})).unwrap();
    let mut job = s.prepare_zone_fill(view(&s).target, true).unwrap();
    let response = super::worker::execute(&job.worker_request().unwrap());
    assert!(job.accept_worker_response(&response).unwrap().is_some());
    assert_eq!(s.project().unwrap().part_groups().groups[0].id, group);
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), native);
    assert_eq!(s.revision(), revision);
    let reopened = crate::persistence::decode_documents(&native).unwrap();
    assert_eq!(reopened.part_groups(), s.project().unwrap().part_groups());
    assert_eq!(reopened.assembly_profiles, s.project().unwrap().assembly_profiles);
    assert_eq!(reopened.board.assembly_profiles, s.project().unwrap().board.assembly_profiles);
    assert_eq!(crate::persistence::encode_documents(reopened).unwrap(), native);
}

/// Recovery observers record authored edits, while shared pour/remove commands only change
/// derived authority. Both command entry points leave the journal baseline and revision intact.
#[test]
fn derived_pour_commands_do_not_report_recoverable_edits() {
    #[derive(Debug, Default)]
    struct Log(std::sync::Mutex<Vec<String>>);
    impl crate::edits::EditObserver for Log {
        /// A snapshot notification is separate from the command log checked here.
        fn opened(&self, _project: Arc<crate::Project>) {}

        /// Retain command identities so an unexpected derived edit cannot hide behind a count.
        fn committed(&self, edit: crate::edits::CommittedEdit) {
            self.0.lock().unwrap().push(edit.command);
        }
    }
    let mut s = fixture(Connection::Solid, 0);
    let log = Arc::new(Log::default());
    s.observe_edits(Some(log.clone()));
    let native = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    let revision = s.revision();
    for command in [REFILL_ZONES, UNFILL_ZONES] {
        s.apply(command, &json!({})).unwrap();
        s.execute(command, &json!({})).unwrap();
    }
    assert_eq!(s.revision(), revision);
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), native);
    assert!(log.0.lock().unwrap().is_empty());
    s.apply("project.rename", &json!({"name":"Recovery still observes edits"})).unwrap();
    assert_eq!(*log.0.lock().unwrap(), ["project.rename"]);
}

/// A valid-source kernel refusal is an unavailable-zone finding, while malformed, foreign,
/// missing-diagnostics and invalid-geometry responses cannot resume a browser check.
#[test]
fn browser_fill_failure_continues_other_checks_but_invalid_responses_fail() {
    let mut s = fixture(Connection::Solid, 0);
    let ids: Vec<_> = view(&s).drawings().iter().map(|d| d.id).collect();
    for id in ids {
        s.apply(crate::DELETE_DRAWING, &json!({"drawing":id,"expected_revision":s.revision()})).unwrap();
    }
    let params = json!({});
    let mut job = s.design_check_job(&params).unwrap();
    let request = job.browser_zone_request().unwrap().unwrap();
    let response = super::worker::execute(&request);
    let wire: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert!(wire["result"]["Err"].as_str().unwrap().contains("closed Board Outline"));
    for invalid in ["not JSON".to_owned(), {
        let mut other = wire.clone();
        other["source"] = json!("foreign");
        other.to_string()
    }] {
        assert!(job.accept_browser_zones(&invalid).is_err());
    }
    job.accept_browser_zones(&response).unwrap();
    while !job.step(7) {}
    let report = job.take_report().unwrap();
    assert!(report.counts.get(&super::super::drc::Kind::ZoneFillUnavailable).copied().unwrap_or(0) > 0);
    assert!(report.counts.get(&super::super::drc::Kind::Unconnected).copied().unwrap_or(0) > 0);
    assert_eq!(json!(report), s.check_design(&params).unwrap());

    let s = fixture(Connection::Solid, 0);
    let mut job = s.design_check_job(&params).unwrap();
    let request = job.browser_zone_request().unwrap().unwrap();
    let response = super::worker::execute(&request);
    let wire: serde_json::Value = serde_json::from_str(&response).unwrap();
    let mut missing = wire.clone();
    missing["diagnostics"] = serde_json::Value::Null;
    assert!(job.accept_browser_zones(&missing.to_string()).unwrap_err().contains("omitted checker diagnostics"));
    assert!(view(&s).filled_zones().is_none(), "malformed success must not publish material");
    let mut broken = wire.clone();
    broken["result"]["Ok"]["members"] = json!([[999999999]]);
    assert!(job.accept_browser_zones(&broken.to_string()).is_err());
    s.prepare_zone_fill(view(&s).target, true).unwrap();
    assert!(job.accept_browser_zones(&response).is_err());
}

/// Incremental phases use the material accepted with zone diagnostics even after the shared
/// slot is replaced. Hosts still reject jobs whose live authority has been revoked.
#[test]
fn incremental_checks_retain_the_fill_used_for_zone_diagnostics() {
    for browser in [false, true] {
        let s = fixture(Connection::Solid, 0);
        let params = json!({});
        let mut job = s.design_check_job(&params).unwrap();
        if browser {
            let request = job.browser_zone_request().unwrap().unwrap();
            job.accept_browser_zones(&super::worker::execute(&request)).unwrap();
        }
        while job.progress().stage != "Copper clearance" {
            assert!(!job.step(32));
        }
        let expected = s.check_design(&params).unwrap();
        s.prepare_zone_fill(view(&s).target, true).unwrap();
        assert!(view(&s).filled_zones().is_none());
        while !job.step(32) {}
        assert_eq!(json!(job.take_report().unwrap()), expected, "browser={browser}");
    }
}

/// Browser DRC cannot consume a winning-looking reply when the same slot already recorded
/// an unavailable fill; equal independently computed material may reuse the canonical winner.
#[test]
fn browser_checker_uses_only_canonical_same_slot_material() {
    for failure in [false, true] {
        let s = fixture(Connection::Solid, 0);
        let target = view(&s).target;
        let mut fill_job = s.prepare_zone_fill(target, false).unwrap();
        let params = json!({"board":target.board});
        let mut checker = s.design_check_job(&params).unwrap();
        let request = checker.browser_zone_request().unwrap().unwrap();
        let response = super::worker::execute(&request);
        assert!(serde_json::from_str::<serde_json::Value>(&response).unwrap()["result"]["Ok"].is_object());
        let expected = if failure {
            assert!(s.fail_zone_fill(fill_job.source(), "Automatic fill worker failed".into()));
            assert!(view(&s).filled_zones().unwrap().is_err());
            None
        } else {
            let request = fill_job.worker_request().unwrap();
            Some(fill_job.accept_worker_response(&super::worker::execute(&request)).unwrap().unwrap())
        };
        if expected.is_some() {
            let mut wrong: serde_json::Value = serde_json::from_str(&response).unwrap();
            let clearance = &mut wrong["result"]["Ok"]["zones"][0]["clearance_nm"];
            *clearance = json!(clearance.as_i64().unwrap() + 1);
            assert!(checker.accept_browser_zones(&wrong.to_string()).unwrap_err().contains("published material"));
        }
        checker.accept_browser_zones(&response).unwrap();
        assert!(checker.source().is_current(&s));
        while !checker.step(32) {}
        let report = checker.take_report().unwrap();
        let unavailable = super::super::drc::Kind::ZoneFillUnavailable;
        if let Some(expected) = expected {
            assert!(!report.counts.contains_key(&unavailable));
            assert!(Arc::ptr_eq(&view(&s).filled_zones().unwrap().unwrap(), &expected));
        } else {
            assert!(report.counts.contains_key(&unavailable));
            assert_eq!(view(&s).filled_zones().unwrap().unwrap_err(), "Automatic fill worker failed");
        }
        assert_eq!(json!(report), s.check_design(&params).unwrap());
    }
}

/// An older native DRC paused before its zone phase must not claim the cache from a
/// newer authored board that has already filled. Reject publication even if drained.
#[test]
fn late_native_check_keeps_newer_authored_fill_current() {
    let mut session = fixture(Connection::Solid, 0);
    let board = view(&session).target;
    let params = json!({"board":board.board});
    let mut late = session.design_check_job(&params).unwrap();
    while late.progress().stage != "Filling copper zones" {
        assert!(!late.step(7));
    }
    assert!(late.source().is_current(&session));
    assert!(view(&session).filled_zones().is_none());
    let zone = view(&session).zones()[0].id;
    session.apply(
        super::super::zones::SET_ZONE,
        &json!({"board":board.board,"zone":zone,"options":Options{connection:Connection::None,..Options::default()},"expected_revision":session.revision()}),
    ).unwrap();
    assert_eq!(session.execute(REFILL_ZONES, &params).unwrap()["zone_fill"]["result"]["state"], "ready");
    let (generation, fill) = view(&session).completed_zone_fill().unwrap();
    let bytes = crate::persistence::encode_documents(session.snapshot().unwrap()).unwrap();
    let revision = session.revision();
    assert!(!late.source().is_current(&session));
    while !late.step(7) {}
    assert!(!late.source().is_current(&session));
    let (still_current, current) = view(&session).completed_zone_fill().expect("obsolete native DRC displaced the newer fill");
    assert_eq!(still_current, generation);
    assert!(Arc::ptr_eq(&current, &fill));
    let mut fresh = session.design_check_job(&params).unwrap();
    while !fresh.step(7) {}
    assert!(fresh.source().is_current(&session));
    assert_eq!(json!(fresh.take_report().unwrap()), session.check_design(&params).unwrap());
    assert_eq!(session.revision(), revision);
    assert_eq!(crate::persistence::encode_documents(session.snapshot().unwrap()).unwrap(), bytes);
}

/// A stricter diagnostic threshold checks retained foreign-zone material without regenerating it.
#[test]
fn stricter_diagnostics_detect_foreign_zone_island_clearance() {
    let mut s = fixture(Connection::Solid, 0);
    let (net, layer) = (view(&s).zones()[0].net, view(&s).zones()[0].layer);
    let geometry = BoardGeometry::new(view(&s));
    let other = obstacles(view(&s), &geometry).unwrap().into_iter().find(|o| o.pad && o.net.is_some() && o.net != Some(net)).unwrap();
    let target = view(&s).net_class_target_for_copper(&other.object.name).unwrap().unwrap();
    let points =
        [[8_000_000, 5_000_000], [16_000_000, 5_000_000], [16_000_000, 15_000_000], [8_000_000, 15_000_000]].map(|[x_nm, y_nm]| Point { x_nm, y_nm });
    s.apply(ADD_ZONE,&json!({"target":target,"layer":layer,"points":points,"options":Options{priority:1,connection:Connection::Solid,..Options::default()},"expected_revision":s.revision()})).unwrap();
    let v = view(&s);
    let fill = v.fill_for_check().unwrap();
    let native = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    let minimum = diagnostics(v, &BoardGeometry::new(v), v.effective_rules().values);
    assert!(!minimum.iter().any(|p| p.message.contains("another zone's clearance")));
    let stricter = diagnostics(v, &BoardGeometry::new(v), super::super::rules::Values { clearance_nm: 500_000, ..v.effective_rules().values });
    let pair = stricter
        .iter()
        .find(|p| p.message.contains("another zone's clearance"))
        .unwrap_or_else(|| panic!("foreign material gap must be checked: {stricter:?}"));
    assert!(matches!(pair.kind, ProblemKind::Clearance));
    assert!(v.zones().iter().any(|z| z.id == pair.zone));
    assert!(v.zones().iter().any(|z| pair.items.contains(&z.id.to_string())));
    assert!(Arc::ptr_eq(&fill, &v.filled_zones().unwrap().unwrap()));
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), native);
}

/// Main's synthetic via membership stays electrically and physically valid through pours,
/// native material-report format 25 and isolated fill transport.
#[test]
fn assigned_via_only_net_joins_its_zone_and_survives_report_worker_transport() {
    let mut s = fixture(Connection::Solid, 0);
    let zone = view(&s).zones()[0].clone();
    s.apply(super::super::zones::DELETE_ZONES, &json!({"zones":[zone.id],"expected_revision":s.revision()})).unwrap();
    s.apply(crate::net_labels::ADD, &json!({"name":"Via only fill","style":"global","x_nm":-90_000_000,"y_nm":0,"expected_revision":s.revision()}))
        .unwrap();
    let registry = s.project().unwrap().inspect_net_registry().unwrap();
    let target =
        json!({"kind":"derived","anchor":registry["nets"].as_array().unwrap().iter().find(|n|n["name"]=="Via only fill").unwrap()["anchor"]});
    s.apply(crate::ADD_VIA, &json!({"at":{"x_nm":12_000_000,"y_nm":20_000_000},"target":target,"expected_revision":s.revision()})).unwrap();
    s.apply(ADD_ZONE,&json!({"layer":zone.layer,"target":target,"points":zone.points,"options":Options{connection:Connection::Solid,..Options::default()},"expected_revision":s.revision()})).unwrap();
    let via = view(&s).vias().last().unwrap().clone();
    let mut setup = serde_json::to_value(view(&s).setup().unwrap()).unwrap();
    let mut material = serde_json::to_value(super::super::materials::Material::new("Worker reports".into()).unwrap()).unwrap();
    material["cti"] = json!([{"cti_v":175,"material_group":"IIIa","basis":"minimum","source":{"document":"Synthetic report"}}]);
    setup.as_object_mut().unwrap().entry("materials").or_insert_with(|| json!([])).as_array_mut().unwrap().push(material);
    s.apply(crate::SET_BOARD_SETUP, &json!({"setup":setup,"expected_revision":s.revision()})).unwrap();
    let bytes = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    assert!(bytes.values().any(|b| String::from_utf8_lossy(b).contains(crate::persistence::CURRENT_BOARD_FORMAT)));
    let mut job = s.prepare_zone_fill(view(&s).target, true).unwrap();
    let request = job.worker_request().unwrap();
    let fill = job.accept_worker_response(&super::worker::execute(&request)).unwrap().unwrap();
    let v = view(&s);
    let geometry = BoardGeometry::new(v);
    assert_eq!(
        obstacles(v, &geometry).unwrap().iter().find(|o| o.object.name == via.id.to_string()).unwrap().net,
        Some(via.net_assignment.unwrap().net)
    );
    let index = geometry.lands.len() + v.tracks().len() + v.vias().iter().position(|v| v.id == via.id).unwrap();
    assert!(fill.zones.iter().any(|z| z.islands.iter().any(|i| i.contacts.contains(&index))));
    assert_eq!(v.copper_nets().unwrap().get(&via.id).map(String::as_str), Some("Via only fill"));
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), bytes);
}

/// The shared route command replaces tracks atomically. Refill uses the resulting copper
/// and keeps an explicitly assigned plane via connected throughout the authored history.
#[test]
fn shove_through_a_pour_rebuilds_its_clearance_and_keeps_the_plane_connection() {
    use crate::board::route::{Mode, Outcome, Request};

    let mut s = fixture(Connection::Solid, 0);
    let v = view(&s);
    let target = v.target;
    let zone = v.zones()[0].clone();
    let at = |x, y| Point { x_nm: x, y_nm: y };
    let via_at = at(18_000_000, 20_000_000);
    let pad = v.ratsnest().unwrap().lines[0].from.clone();
    let pad_key = (pad.footprint, pad.pad.number.as_str().to_owned());
    let pad_address = format!("{}:{}", pad_key.0, pad_key.1);
    let via_target = v.net_class_target_for_copper(&pad_address).unwrap().unwrap();
    s.apply(crate::ADD_VIA, &json!({"at":via_at,"target":via_target,"expected_revision":s.revision()})).unwrap();
    s.apply(
        crate::ADD_TRACKS,
        &json!({"layer":zone.layer,"width_nm":500_000,"points":[at(0,20_000_000),at(10_000_000,20_000_000)],"expected_revision":s.revision()}),
    )
    .unwrap();
    let original_track = view(&s).tracks()[0].id;
    let via = view(&s).vias()[0].id;
    let before = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    let check_fill = |s: &Session| {
        let v = view(s);
        let filled = v.fill_for_check().unwrap();
        assert!(filled.problems.is_empty(), "{:?}", filled.problems);
        assert_eq!(filled.copper.vias[&via], filled.copper.pads[&pad_key]);
        for object in obstacles(v, &BoardGeometry::new(v)).unwrap().iter().filter(|o| o.net != Some(zone.net)) {
            let keepout = region(&object.object.contour, v.effective_rules().values.clearance_nm).unwrap();
            for island in &filled.zones[0].islands {
                assert!(clip(&island.region, &keepout, Operation::Intersection).unwrap().is_empty(), "clearance to {}", object.object.name);
            }
        }
        filled
    };
    let old_fill = check_fill(&s);
    let request = Request {
        head: at(2_000_000, 22_000_000),
        target: at(8_000_000, 20_100_000),
        origin: None,
        layer: zone.layer,
        width_nm: 250_000,
        posture: Default::default(),
        flipped: false,
        previous: Vec::new(),
        mode: Mode::Shove,
        merge_same_net: false,
        fixed: Vec::new(),
    };
    let q = s.clearance_query_with_rules(target, &json!({})).unwrap();
    let plan = s.plan_route(&q, &request, Mode::Shove.default_probe_budget(), &|| false).unwrap();
    assert_eq!(plan.outcome, Outcome::Reached, "{plan:?}");
    assert!(plan.replacements.iter().any(|replacement| replacement.track == original_track), "{plan:?}");
    assert!(Arc::ptr_eq(&old_fill, &view(&s).filled_zones().unwrap().unwrap()));
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), before);
    let revision = s.revision();
    s.apply(
        crate::ADD_TRACKS,
        &json!({"layer":zone.layer,"width_nm":request.width_nm,"points":plan.points,"replacements":plan.replacements,"expected_revision":revision}),
    )
    .unwrap();
    assert_eq!(s.revision(), revision + 1);
    assert!(!q.authority().is_current(&s));
    assert!(view(&s).filled_zones().is_none());
    let after = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    let new_fill = check_fill(&s);
    assert!(!Arc::ptr_eq(&old_fill, &new_fill));
    s.apply("edit.undo", &serde_json::Value::Null).unwrap();
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), before);
    assert!(view(&s).filled_zones().is_none());
    check_fill(&s);
    s.apply("edit.redo", &serde_json::Value::Null).unwrap();
    assert_eq!(crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap(), after);
    assert!(view(&s).filled_zones().is_none());
    check_fill(&s);
}

#[test]
fn explicit_pour_changes_revoke_route_and_edit_sources_at_the_same_revision() {
    let s = fixture(Connection::Solid, 0);
    let target = view(&s).target;
    let query = s.clearance_query_with_rules(target, &json!({})).unwrap();
    let planning = s.route_planning(target).unwrap();
    let editing = s.copper_preparation(target).unwrap();
    let revision = s.revision();
    s.unfill_zones(&json!({})).unwrap();
    assert_eq!(s.revision(), revision);
    assert!(!query.authority().is_current(&s));
    assert!(!planning.source().is_current(&s));
    assert!(!editing.source().is_current(&s));

    let query = s.clearance_query_with_rules(target, &json!({})).unwrap();
    let job = s.prepare_zone_refill(&json!({})).unwrap();
    assert_eq!(s.revision(), revision);
    assert!(!query.authority().is_current(&s));
    assert!(job.source().is_current(&s));
}

/// Local thermal clipping keeps a spoke only if it can reach the original body. A foreign
/// keepout that blocks one direction and a neighboring pad's gap exercise both subtractions.
#[test]
fn local_thermal_calculation_matches_the_whole_plane_boolean() {
    let rect = |x0, y0, x1, y1| Regions::polygon(&[[x0, y0], [x1, y0], [x1, y1], [x0, y1]]).unwrap();
    let stock = rect(0, 0, 10_000_000, 10_000_000);
    let foreign = vec![rect(5_800_000, 3_000_000, 6_000_000, 7_000_000)];
    let gaps = vec![rect(4_000_000, 4_000_000, 5_900_000, 6_000_000), rect(2_000_000, 4_000_000, 3_200_000, 6_000_000)];
    let spokes = [
        rect(3_500_000, 4_900_000, 5_000_000, 5_100_000),
        rect(4_900_000, 4_900_000, 5_700_000, 5_100_000),
        rect(4_900_000, 4_900_000, 5_100_000, 10_300_000),
        rect(2_500_000, 4_900_000, 4_500_000, 5_100_000),
        rect(5_100_000, 4_500_000, 5_950_000, 4_700_000),
        rect(5_100_000, 5_300_000, 6_300_000, 5_500_000),
    ];
    let base = clip(&stock, &Regions::union_all(&foreign).unwrap(), Operation::Difference).unwrap();
    let body = clip(&base, &Regions::union_all(&gaps).unwrap(), Operation::Difference).unwrap();
    let accepted: Vec<_> = spokes
        .iter()
        .map(|s| clip(s, &base, Operation::Intersection).unwrap())
        .filter(|s| !clip(s, &body, Operation::Intersection).unwrap().is_empty())
        .collect();
    let expected = clip(&body, &Regions::union_all(&accepted).unwrap(), Operation::Union).unwrap();
    let mut keepouts = cuts::Cuts::new(foreign);
    let remaining = cuts::thermal_gaps(Some(&stock), &keepouts, gaps, spokes.into_iter().map(Ok), None).unwrap();
    keepouts.shapes.extend(remaining);
    let found = Cuts::new(keepouts.shapes).subtract(stock, None).unwrap();
    for (a, b) in [(&expected, &found), (&found, &expected)] {
        assert!(clip(a, b, Operation::Difference).unwrap().is_empty());
    }
}

/// A track reaching through a zone edge must leave the interior hole batch intact.
#[test]
fn boundary_cut_preserves_the_separate_interior_holes() {
    let rect = |x0, y0, x1, y1| Regions::polygon(&[[x0, y0], [x1, y0], [x1, y1], [x0, y1]]).unwrap();
    let stock = rect(0, 0, 25_000_000, 8_000_000);
    let centers: Vec<_> = (1..=20).map(|i| [i * 1_000_000, 2_000_000]).collect();
    let mut holes: Vec<_> = centers.iter().map(|center| Regions::circle(*center, 500_000).unwrap()).collect();
    holes.push(rect(22_000_000, -1_000_000, 24_000_000, 3_000_000));
    let expected = clip(&stock, &Regions::union_all(&holes).unwrap(), Operation::Difference).unwrap();
    let found = Cuts::new(holes).subtract(stock, None).unwrap();
    assert!((found.area().unwrap().value_nm2 - expected.area().unwrap().value_nm2).abs() < 100.);
    assert_eq!(found.contains([23_000_000, 2_000_000]).unwrap(), Some(false));
    assert_eq!(found.contains([23_000_000, 4_000_000]).unwrap(), Some(true));
    for center in centers {
        assert_eq!(found.contains(center).unwrap(), Some(false));
    }
}

/// Two disjoint cutters can have overlapping envelopes after their local union.
/// Their exact subtraction and an outline-crossing cut must leave the independent
/// holes on the large-face path, including when the remaining plane has two islands.
#[test]
fn complex_clearance_does_not_send_all_the_planes_holes_through_the_boolean_budget() {
    let stock = Regions::polygon(&[[0, 0], [20_000_000, 0], [20_000_000, 11_000_000], [0, 11_000_000]]).unwrap();
    let pad = Regions::rounded_core(&[[0, 0], [150_000, 0], [150_000, 150_000], [0, 150_000]], 25_000.).unwrap();
    let mut cuts: Vec<_> = (0..1050).map(|i| pad.place_profile([500_000 + (i % 50) * 300_000, 500_000 + (i / 50) * 300_000]).unwrap()).collect();
    cuts.push(
        Regions::polygon(&[
            [16_000_000, 7_000_000],
            [18_000_000, 7_000_000],
            [18_000_000, 7_300_000],
            [16_300_000, 7_300_000],
            [16_300_000, 9_000_000],
            [16_000_000, 9_000_000],
        ])
        .unwrap(),
    );
    cuts.push(Regions::polygon(&[[16_600_000, 7_600_000], [17_000_000, 7_600_000], [17_000_000, 8_000_000], [16_600_000, 8_000_000]]).unwrap());
    cuts.push(Regions::polygon(&[[15_500_000, -1_000_000], [15_650_000, -1_000_000], [15_650_000, 12_000_000], [15_500_000, 12_000_000]]).unwrap());

    let material = Cuts::new(cuts).subtract(stock, None).unwrap();
    assert_eq!(material.region_count(), 2);
    for point in [[550_000, 550_000], [16_150_000, 8_000_000], [16_800_000, 7_800_000], [15_600_000, 5_000_000]] {
        assert_eq!(material.contains(point).unwrap(), Some(false));
    }
    assert_eq!(material.contains([17_100_000, 8_000_000]).unwrap(), Some(true));
    for island in material.islands() {
        assert!(!island.display_mesh(5_000).unwrap().triangles.is_empty());
    }
}

/// Two Board Outline rectangles of equal size, one around every fixture footprint and one empty,
/// under one zone of a pad's net. The zone fills one island on each.
pub(super) fn two_islands(remove_unconnected_islands: bool) -> Session {
    let mut s = routed_fixture();
    super::super::drc::tests::outline(&mut s);
    let outline = view(&s).layers().into_iter().find(|layer| layer.purpose == super::super::setup::LayerPurpose::Outline).unwrap().id;
    let p = |x: i64, y: i64| json!({"x_nm":x,"y_nm":y});
    s.apply(
        crate::ADD_DRAWING,
        &json!({"layer":outline,"points":[p(35_000_000,-5_000_000),p(65_000_000,-5_000_000),p(65_000_000,35_000_000),p(35_000_000,35_000_000)],"closed":true,"expected_revision":s.revision()}),
    )
    .unwrap();
    let pad = {
        let line = view(&s).ratsnest().unwrap().lines[0].clone();
        format!("{}:{}", line.from.footprint, line.from.pad.number.as_str())
    };
    let target = view(&s).net_class_target_for_copper(&pad).unwrap().unwrap();
    let layer = copper_layers(&s)[0];
    let points = [[-5_000_000, -5_000_000], [65_000_000, -5_000_000], [65_000_000, 35_000_000], [-5_000_000, 35_000_000]]
        .map(|[x_nm, y_nm]| Point { x_nm, y_nm });
    let options = Options { connection: Connection::Solid, remove_unconnected_islands, ..Options::default() };
    s.apply(ADD_ZONE, &json!({"layer":layer,"target":target,"points":points,"options":options,"expected_revision":s.revision()})).unwrap();
    s
}

/// Connection removal drops the island that touches none of the zone net's copper, keeps an
/// island of the same size that does, and reports the removed island with its reason.
#[test]
fn unconnected_island_removal_keeps_a_connected_island_of_the_same_size() {
    let kept = compute(view(&two_islands(false))).unwrap();
    assert_eq!(kept.zones[0].islands.len(), 2);
    assert!(kept.zones[0].removed.is_empty());
    assert_eq!(kept.zones[0].islands.iter().filter(|island| island.contacts.is_empty()).count(), 1);

    let s = two_islands(true);
    let target = view(&s).target;
    let filled = compute(view(&s)).unwrap();
    let zone = &filled.zones[0];
    assert_eq!(zone.islands.len(), 1);
    assert!(!zone.islands[0].contacts.is_empty());
    let connected = zone.islands[0].region.bounds_nm().unwrap();
    assert!(connected[2] < 30_000_000.0, "{connected:?}");
    assert_eq!(zone.dropped, 1);
    let [removed] = zone.removed.as_slice() else { panic!("{:?}", zone.removed) };
    assert_eq!(removed.reason, RemovalReason::Unconnected);
    assert!(removed.bounds_nm[0] > 30_000_000.0, "{removed:?}");
    assert!(removed.area_nm2 >= zone.islands[0].region.area().unwrap().value_nm2);
    assert!(filled.problems.is_empty(), "{:?}", filled.problems);

    let mut s = s;
    let inspected = s.execute(super::REFILL_ZONES, &json!({"board":target.board})).unwrap();
    let report = &inspected["zone_fill"]["result"]["zones"][0];
    assert_eq!(report["islands"], 1);
    assert_eq!(report["dropped"], 1);
    assert_eq!(report["removed"][0]["reason"], "unconnected");
    assert_eq!(report["removed"][0]["bounds_nm"], json!(removed.bounds_nm));
}

/// Minimum-area removal now reports each removed island with its reason.
#[test]
fn minimum_area_removal_reports_each_removed_island() {
    let filled = compute(view(&fixture(Connection::Solid, 5_000_000_000_000_000))).unwrap();
    let zone = &filled.zones[0];
    assert!(zone.islands.is_empty());
    assert_eq!(zone.removed.len(), zone.dropped);
    assert!(zone.removed.iter().all(|removed| removed.reason == RemovalReason::MinimumArea && removed.area_nm2 > 0.0));
}

/// The browser worker carries the removal report and refuses one that disagrees with its count.
#[test]
fn worker_transport_carries_and_checks_the_removal_report() {
    let s = two_islands(true);
    let mut job = s.prepare_zone_fill(view(&s).target, false).unwrap();
    let request = job.worker_request().unwrap();
    let response = super::worker::execute(&request);
    let filled = job.accept_worker_response(&response).unwrap().unwrap();
    assert_eq!(filled.zones[0].removed, compute(view(&s)).unwrap().zones[0].removed);
    let mut wrong: serde_json::Value = serde_json::from_str(&response).unwrap();
    wrong["result"]["Ok"]["zones"][0]["removed"] = json!([]);
    let mut job = s.prepare_zone_fill(view(&s).target, true).unwrap();
    let _ = job.worker_request().unwrap();
    assert!(job.accept_worker_response(&wrong.to_string()).unwrap_err().contains("removal report"));
}

/// All saves use the current format and record the policy even when off. Older boards
/// load with the policy off and migrate on save without changing their zone behavior.
#[test]
fn island_policy_storage_round_trips_and_is_refused_in_other_formats() {
    use crate::persistence::{decode_documents, encode_documents};
    let board_path = crate::persistence::test_board_path;
    let no_zones = encode_documents(routed_fixture().snapshot().unwrap()).unwrap();
    let no_zones_board: serde_json::Value = serde_json::from_slice(&no_zones[&board_path(&no_zones)]).unwrap();
    assert_eq!(no_zones_board["format"], "pcbcraft-board/59");
    assert!(no_zones_board.get("zones").is_none());
    assert_eq!(encode_documents(decode_documents(&no_zones).unwrap()).unwrap(), no_zones);

    let mut s = two_islands(false);
    let plain = encode_documents(s.snapshot().unwrap()).unwrap();
    let path = board_path(&plain);
    let plain_board: serde_json::Value = serde_json::from_slice(&plain[&path]).unwrap();
    assert_eq!(plain_board["format"], "pcbcraft-board/59");
    assert_eq!(plain_board["zones"][0]["options"]["remove_unconnected_islands"], false);
    assert_eq!(encode_documents(decode_documents(&plain).unwrap()).unwrap(), plain);

    for format in ["pcbcraft-board/43", "pcbcraft-board/42", "pcbcraft-board/20"] {
        let mut legacy = plain.clone();
        let mut old_board = plain_board.clone();
        old_board["format"] = json!(format);
        legacy.insert(path.clone(), serde_json::to_vec(&old_board).unwrap());
        assert!(decode_documents(&legacy).unwrap_err().contains("forbidden in earlier formats"));
        old_board["zones"][0]["options"].as_object_mut().unwrap().remove("remove_unconnected_islands");
        legacy.insert(path.clone(), serde_json::to_vec(&old_board).unwrap());
        let reopened = decode_documents(&legacy).unwrap();
        assert!(!reopened.board.zones[0].options.remove_unconnected_islands);
        let target = reopened.board_target().unwrap();
        assert_eq!(compute(reopened.board_view(target).unwrap()).unwrap().zones[0].islands.len(), 2);
        assert_eq!(encode_documents(reopened).unwrap(), plain);
    }

    let zone = view(&s).zones()[0].clone();
    let options = Options { remove_unconnected_islands: true, ..zone.options };
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone.id,"options":options,"expected_revision":s.revision()})).unwrap();
    let saved = encode_documents(s.snapshot().unwrap()).unwrap();
    let board: serde_json::Value = serde_json::from_slice(&saved[&path]).unwrap();
    assert_eq!(board["format"], "pcbcraft-board/59");
    assert_eq!(board["zones"][0]["options"]["remove_unconnected_islands"], true);
    let reopened = decode_documents(&saved).unwrap();
    assert!(reopened.board.zones[0].options.remove_unconnected_islands);
    assert_eq!(encode_documents(reopened).unwrap(), saved);

    let mut older = saved.clone();
    let mut older_board = board.clone();
    older_board["format"] = json!("pcbcraft-board/43");
    older.insert(path.clone(), serde_json::to_vec(&older_board).unwrap());
    assert!(decode_documents(&older).unwrap_err().contains("forbidden in earlier formats"));
    let mut incomplete = plain;
    let mut incomplete_board = plain_board;
    incomplete_board["zones"][0]["options"].as_object_mut().unwrap().remove("remove_unconnected_islands");
    incomplete.insert(path, serde_json::to_vec(&incomplete_board).unwrap());
    assert!(decode_documents(&incomplete).unwrap_err().contains("required in pcbcraft-board/59"));
}

/// A pour clears unknown arcs on its layer and keeps same-net arc membership through the worker.
#[test]
fn circular_copper_refills_with_clearance_and_matching_worker_contacts() {
    use super::super::arc::{ArcTrack, Direction, SET_ARCS};

    let mut s = fixture(Connection::Solid, 0);
    let [front, back] = copper_layers(&s).try_into().unwrap();
    let anchor = view(&s).ratsnest().unwrap().lines[0].from.clone();
    let p = |x_nm, y_nm| Point { x_nm, y_nm };
    let arc = |id, layer, start: Point| ArcTrack {
        id: Uuid::from_u128(id),
        layer,
        width_nm: 200_000,
        center: p(start.x_nm, start.y_nm + 2_000_000),
        start,
        end: p(start.x_nm + 2_000_000, start.y_nm + 2_000_000),
        direction: Direction::Clockwise,
    };
    let own = arc(1, front, anchor.position);
    let foreign = arc(2, front, p(8_000_000, 12_000_000));
    let opposite = arc(3, back, p(14_000_000, 12_000_000));
    let target = view(&s).target;
    s.apply(SET_ARCS, &json!({"arcs":[own,foreign,opposite],"board":target.board,"expected_revision":s.revision()})).unwrap();
    let v = view(&s);
    let native = compute(v).unwrap();
    let area_has = |at| native.zones[0].islands.iter().any(|island| island.region.contains(at).unwrap() == Some(true));
    let pad = (anchor.footprint.clone(), anchor.pad.number.as_str().to_owned());
    assert_eq!(native.copper.arcs[&Uuid::from_u128(1)], native.copper.pads[&pad]);
    let own_node = super::super::track::lands(v).len() + v.tracks().len() + v.vias().len();
    assert!(native.zones[0].islands.iter().any(|island| island.contacts.contains(&own_node)));
    assert_ne!(native.copper.arcs[&Uuid::from_u128(2)], native.copper.pads[&pad]);
    assert!(!area_has([8_000_000, 12_000_000]));
    assert!(!area_has([8_000_000, 11_800_000]));
    assert!(area_has([8_000_000, 11_600_000]));
    assert!(area_has([14_000_000, 12_000_000]));
    let mut job = s.prepare_zone_fill(target, true).unwrap();
    let request = job.worker_request().unwrap();
    let response = super::worker::execute(&request);
    let accepted = job.accept_worker_response(&response).unwrap().unwrap();
    assert_eq!(accepted.copper, native.copper);
    assert_eq!(accepted.zones[0].islands[0].contacts, native.zones[0].islands[0].contacts);
    let mut corrupted: serde_json::Value = serde_json::from_str(&response).unwrap();
    corrupted["result"]["Ok"]["arcs"] = json!({});
    let mut job = s.prepare_zone_fill(target, true).unwrap();
    let _ = job.worker_request().unwrap();
    assert!(job.accept_worker_response(&corrupted.to_string()).is_err());
    let revision = s.revision();
    let poured = s.execute(REFILL_ZONES, &json!({})).unwrap();
    assert_eq!(poured["zone_fill"]["result"]["state"], "ready");
    s.execute(UNFILL_ZONES, &json!({})).unwrap();
    assert_eq!(s.execute(INSPECT_FILL, &json!({})).unwrap()["zone_fill"]["result"]["state"], "unfilled");
    assert_eq!(revision, s.revision());
}

/// Board checks use the retained curved clearance cut, including when zone diagnostics
/// are calculated in the browser worker under a stricter request rule.
#[test]
fn stricter_zone_clearance_reports_curved_copper_in_native_and_worker_checks() {
    use super::super::{
        arc::{ArcTrack, Direction, SET_ARCS},
        drc::CHECK_DESIGN,
        zones::SET_ZONE,
    };

    let mut s = fixture(Connection::Solid, 0);
    let board = view(&s).target.board;
    let zone = &view(&s).zones()[0];
    let zone_id = zone.id;
    let point = |x_nm, y_nm| Point { x_nm, y_nm };
    let arc = ArcTrack {
        id: Uuid::from_u128(1),
        layer: zone.layer,
        width_nm: 200_000,
        center: point(8_000_000, 14_000_000),
        start: point(8_000_000, 12_000_000),
        end: point(10_000_000, 14_000_000),
        direction: Direction::Clockwise,
    };
    let pair = json!([zone_id.to_string(), arc.id.to_string()]);
    // The zone approaches the middle of the sweep and is over 1 mm from both endpoint centers.
    let points = [point(9_200_000, 11_800_000), point(9_800_000, 11_800_000), point(9_800_000, 12_800_000), point(9_200_000, 12_800_000)];
    s.apply(SET_ZONE, &json!({"zone":zone_id, "points":points, "expected_revision":s.revision()})).unwrap();
    s.apply(SET_ARCS, &json!({"board":board, "arcs":[arc], "expected_revision":s.revision()})).unwrap();

    let params = json!({"clearance_nm":500_000});
    let mut job = s.design_check_job(&params).unwrap();
    let request = job.browser_zone_request().unwrap().unwrap();
    job.accept_browser_zones(&super::worker::execute(&request)).unwrap();
    while !job.step(7) {}

    let arc_zone_clearance = |report: &serde_json::Value| {
        assert!(report["counts"]["unsupported_geometry"].is_null(), "{report:#}");
        assert!(report["counts"]["zone_fill_unavailable"].is_null(), "{report:#}");
        report["violations"].as_array().unwrap().iter().any(|finding| finding["kind"] == "clearance" && finding["items"] == pair)
    };
    let normal = s.execute(CHECK_DESIGN, &json!({})).unwrap();
    assert!(!arc_zone_clearance(&normal["design_check"]), "{normal:#}");
    let stricter = s.execute(CHECK_DESIGN, &params).unwrap();
    let report = &stricter["design_check"];
    assert!(arc_zone_clearance(report), "{report:#}");
    assert_eq!(json!(job.take_report().unwrap()), *report);
}

/// Two 10 mm squares joined by a 0.1 mm neck, as one solid zone on an empty Board Outline
/// rectangle beside the fixture, with an optional minimum neck width.
fn necked(min_neck_width_nm: Option<i64>) -> Session {
    let mut s = routed_fixture();
    super::super::drc::tests::outline(&mut s);
    let outline = view(&s).layers().into_iter().find(|layer| layer.purpose == super::super::setup::LayerPurpose::Outline).unwrap().id;
    let p = |x: i64, y: i64| json!({"x_nm":x,"y_nm":y});
    s.apply(
        crate::ADD_DRAWING,
        &json!({"layer":outline,"points":[p(35_000_000,-5_000_000),p(65_000_000,-5_000_000),p(65_000_000,35_000_000),p(35_000_000,35_000_000)],"closed":true,"expected_revision":s.revision()}),
    )
    .unwrap();
    let pad = {
        let line = view(&s).ratsnest().unwrap().lines[0].clone();
        format!("{}:{}", line.from.footprint, line.from.pad.number.as_str())
    };
    let target = view(&s).net_class_target_for_copper(&pad).unwrap().unwrap();
    let layer = copper_layers(&s)[0];
    let points = [
        [36_000_000, 0],
        [46_000_000, 0],
        [46_000_000, 4_950_000],
        [50_000_000, 4_950_000],
        [50_000_000, 0],
        [60_000_000, 0],
        [60_000_000, 10_000_000],
        [50_000_000, 10_000_000],
        [50_000_000, 5_050_000],
        [46_000_000, 5_050_000],
        [46_000_000, 10_000_000],
        [36_000_000, 10_000_000],
    ]
    .map(|[x_nm, y_nm]| Point { x_nm, y_nm });
    let options = Options { connection: Connection::Solid, min_neck_width_nm, ..Options::default() };
    s.apply(ADD_ZONE, &json!({"layer":layer,"target":target,"points":points,"options":options,"expected_revision":s.revision()})).unwrap();
    s
}

/// The 15° tip is visible in the read-only shared check on current copper. The same
/// check stops reporting it when neck cleanup rounds it away, although the saved tip
/// remains in the authored outline. Isolated browser preparation reports the same tip.
#[test]
fn zone_check_reports_a_fifteen_degree_tip_only_before_cleanup() -> Result<(), String> {
    let mut s = necked(None);
    let zone = view(&s).zones()[0].clone();
    let tip = Point { x_nm: 60_000_000, y_nm: 5_000_000 };
    // atan(2.63305 / 20) is approximately 7.5° on each side of the tip.
    let points = [Point { x_nm: 40_000_000, y_nm: 2_366_950 }, tip, Point { x_nm: 40_000_000, y_nm: 7_633_050 }];
    let set_zone = super::super::zones::SET_ZONE;
    s.apply(set_zone, &json!({"zone":zone.id,"points":points,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
    let params = json!({});
    let revision = s.revision();
    let before = crate::persistence::encode_documents(s.snapshot().ok_or("missing board snapshot")?)?;
    let expected = s.execute(crate::CHECK_DESIGN, &params).map_err(|e| e.to_string())?["design_check"].clone();
    assert_eq!(expected["counts"]["zone_acute_angle"], 1, "{expected}");
    assert_eq!(expected["counts"]["zone_shape_check_unavailable"], serde_json::Value::Null, "{expected}");
    let violations = expected["violations"].as_array().ok_or("missing findings")?;
    assert!(violations.iter().any(|v| v["kind"] == "zone_acute_angle" && v["items"] == json!([zone.id]) && v["at"] == json!(tip)));

    let mut job = s.design_check_job(&params).map_err(|e| e.to_string())?;
    let request = job.browser_zone_request().ok_or("missing fill worker request")??;
    job.accept_browser_zones(&super::worker::execute(&request))?;
    while !job.step(7) {}
    assert_eq!(json!(job.take_report().ok_or("missing isolated report")?), expected);
    assert_eq!(s.revision(), revision);
    assert_eq!(crate::persistence::encode_documents(s.snapshot().ok_or("missing board snapshot")?)?, before);

    let options = Options { min_neck_width_nm: Some(150_000), ..zone.options };
    s.apply(set_zone, &json!({"zone":zone.id,"options":options,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
    assert!(view(&s).zones()[0].points.contains(&tip));
    let cleaned = s.check_design(&params).map_err(|e| e.to_string())?;
    for kind in ["zone_acute_angle", "zone_sliver", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(cleaned["counts"][kind].is_null(), "{kind}: {cleaned}");
    }
    Ok(())
}

/// Width diagnostics use current material, not how many cuts the last fill reported.
/// A narrow bridge has no acute corner; it is found at the bridge and gone after cleanup.
#[test]
fn zone_check_locates_a_narrow_bridge_without_reporting_an_acute_angle() -> Result<(), String> {
    let before = necked(None).check_design(&json!({})).map_err(|e| e.to_string())?;
    assert_eq!(before["counts"]["zone_sliver"], 1, "{before}");
    assert!(before["counts"]["zone_acute_angle"].is_null(), "{before}");
    let hit = before["violations"].as_array().and_then(|v| v.iter().find(|row| row["kind"] == "zone_sliver")).ok_or("missing sliver")?;
    assert!(hit["at"]["x_nm"].as_i64().is_some_and(|x| (46_000_000..50_000_000).contains(&x)), "{hit}");
    let after = necked(Some(150_000)).check_design(&json!({})).map_err(|e| e.to_string())?;
    assert!(after["counts"]["zone_sliver"].is_null() && after["counts"]["zone_shape_check_unavailable"].is_null(), "{after}");
    Ok(())
}

/// A short tab has no acute tip and losing it doesn't change the plane's topology.
#[test]
fn zone_check_locates_a_short_copper_tab_only_before_cleanup() -> Result<(), String> {
    let mut s = necked(None);
    let zone = view(&s).zones()[0].clone();
    let (cx, base) = (46_000_000, 8_000_000);
    // A 60 × 50 µm tab on a long edge, small enough to escape the old perimeter gate.
    let points = [
        [-1_000_000, -1_000_000],
        [1_000_000, -1_000_000],
        [1_000_000, 0],
        [30_000, 0],
        [30_000, 50_000],
        [-30_000, 50_000],
        [-30_000, 0],
        [-1_000_000, 0],
    ]
    .map(|[dx, dy]| Point { x_nm: cx + dx, y_nm: base + dy });
    let set_zone = super::super::zones::SET_ZONE;
    s.apply(set_zone, &json!({"zone":zone.id,"points":points,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
    let params = json!({});
    let before = s.check_design(&params).map_err(|e| e.to_string())?;
    for kind in ["zone_acute_angle", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(before["counts"][kind].is_null(), "{kind}: {before}");
    }
    assert_eq!(before["counts"]["zone_sliver"], 1, "{before}");
    let hit = before["violations"].as_array().and_then(|rows| rows.iter().find(|row| row["kind"] == "zone_sliver")).ok_or("missing tab sliver")?;
    assert_eq!(hit["items"], json!([zone.id]), "{hit}");
    assert!(hit["at"]["x_nm"].as_i64().is_some_and(|x| (cx - 30_000..=cx + 30_000).contains(&x)), "{hit}");
    assert!(hit["at"]["y_nm"].as_i64().is_some_and(|y| (base + 6_300..base + 50_000).contains(&y)), "{hit}");

    let options = Options { min_neck_width_nm: Some(150_000), ..zone.options };
    s.apply(set_zone, &json!({"zone":zone.id,"options":options,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
    let after = s.check_design(&params).map_err(|e| e.to_string())?;
    for kind in ["zone_sliver", "zone_acute_angle", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(after["counts"][kind].is_null(), "{kind}: {after}");
    }
    Ok(())
}

/// A flat tip hides the acute angle between the flanks, but opening still loses
/// the sub-width part of the tapered finger and the width check must locate it.
#[test]
fn zone_check_locates_a_tapered_copper_finger_only_before_cleanup() -> Result<(), String> {
    let mut s = necked(None);
    let zone = view(&s).zones()[0].clone();
    let (base_x, center_y) = (47_000_000, 9_000_000);
    // 180 µm root to 40 µm flat tip over 500 µm: the flanks converge at
    // about 16°, but no actual convex vertex is sharper than 90°.
    let points = [
        [-2_000_000, -1_000_000],
        [0, -1_000_000],
        [0, -90_000],
        [500_000, -20_000],
        [500_000, 20_000],
        [0, 90_000],
        [0, 1_000_000],
        [-2_000_000, 1_000_000],
    ]
    .map(|[dx, dy]| Point { x_nm: base_x + dx, y_nm: center_y + dy });
    let set_zone = super::super::zones::SET_ZONE;
    s.apply(set_zone, &json!({"zone":zone.id,"points":points,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
    let params = json!({"min_track_width_nm":150_000});
    let before = s.check_design(&params).map_err(|e| e.to_string())?;
    for kind in ["zone_acute_angle", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(before["counts"][kind].is_null(), "{kind}: {before}");
    }
    assert_eq!(before["counts"]["zone_sliver"], 1, "{before}");
    let hit = before["violations"].as_array().and_then(|rows| rows.iter().find(|row| row["kind"] == "zone_sliver")).ok_or("missing finger sliver")?;
    assert_eq!(hit["items"], json!([zone.id]), "{hit}");
    assert!(hit["at"]["x_nm"].as_i64().is_some_and(|x| (base_x + 175_000..base_x + 500_000).contains(&x)), "{hit}");
    assert!(hit["at"]["y_nm"].as_i64().is_some_and(|y| (y - center_y).abs() <= 1), "{hit}");

    let options = Options { min_neck_width_nm: Some(150_000), ..zone.options };
    s.apply(set_zone, &json!({"zone":zone.id,"options":options,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
    assert_eq!(compute(view(&s))?.zones[0].islands.len(), 1, "cleanup must retain the main copper");
    let after = s.check_design(&params).map_err(|e| e.to_string())?;
    for kind in ["zone_sliver", "zone_acute_angle", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(after["counts"][kind].is_null(), "{kind}: {after}");
    }
    Ok(())
}

/// Keep one real check-design path while supplying retained copper with a large
/// independent clearance batch, instead of adding a thousand unrelated command edits.
#[test]
fn zone_check_handles_a_dense_assembled_plane() -> Result<(), String> {
    let mut s = necked(None);
    let zone = view(&s).zones()[0].id;
    let stock_bounds = [38_000_000, 1_000_000, 60_000_000, 22_000_000];
    let [x0, y0, x1, y1] = stock_bounds;
    let points = [[x0, y0], [x1, y0], [x1, y1], [x0, y1]].map(|[x_nm, y_nm]| Point { x_nm, y_nm });
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone,"points":points,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
    let v = view(&s);
    let job = s.prepare_zone_fill(v.target, false).map_err(|e| e.to_string())?;
    let mut filled = Arc::unwrap_or_clone(compute(v)?);
    let stock = rect(stock_bounds)?;
    // Same eight-edge analytic clearance profile as the assembled Boolean-budget
    // fixture, with separation safely greater than the check's neck width.
    let pad = Regions::rounded_core(&[[0, 0], [150_000, 0], [150_000, 150_000], [0, 150_000]], 25_000.).map_err(|e| e.to_string())?;
    let holes = (0..1050)
        .map(|i| pad.place_profile([39_000_000 + (i % 35) * 500_000, 2_000_000 + (i / 35) * 500_000]).ok_or("invalid test clearance"))
        .collect::<Result<Vec<_>, _>>()?;
    let region = Cuts::new(holes).subtract(stock, None)?;
    assert_eq!((region.region_count(), region.hole_count()), (1, 1050));
    assert!(open_island(&region, neck_erosion_nm(150_000), None).is_err(), "fixture must require windows");
    let island = &mut filled.zones[0].islands[0];
    island.mesh = region.display_mesh(5_000).map_err(|e| e.to_string())?;
    island.region = region;
    job.slot.set(Ok(Arc::new(filled))).map_err(|_| "fill fixture slot already set")?;

    let report = s.check_design(&json!({})).map_err(|e| e.to_string())?;
    for kind in ["zone_fill_unavailable", "zone_shape_check_unavailable"] {
        assert!(report["counts"][kind].is_null(), "{kind}: {report}");
    }
    let mut native = s.design_check_job(&json!({})).map_err(|e| e.to_string())?;
    let mut windows = 0;
    let mut finished = false;
    for _ in 0..100_000 {
        if native.step(1) {
            assert!(windows > 1, "each step must visit at most one fallback window");
            assert_eq!(json!(native.take_report().ok_or("no native report")?), report);
            finished = true;
            break;
        }
        assert!(native.take_report().is_none());
        let progress = native.progress();
        if progress.stage == "Checking zone width windows" {
            assert!(progress.completed <= windows + 1);
            windows = progress.completed;
        }
    }
    if !finished {
        return Err("fixture did not finish within the step bound".into());
    }
    let mut reported = Vec::new();
    let mut batched = s.design_check_job(&json!({})).map_err(|e| e.to_string())?;
    for _ in 0..1_000 {
        let done = batched.step_reporting(256, &mut |progress| {
            if progress.stage == "Checking zone width windows" {
                reported.push(progress.completed);
            }
        });
        if done {
            assert!(reported.len() >= 2 && reported.contains(&1) && reported.contains(&2), "{reported:?}");
            assert_eq!(json!(batched.take_report().ok_or("no batched report")?), report);
            return Ok(());
        }
    }
    Err("batched fixture did not finish within the step bound".into())
}

/// All corners are at least 45°. None is a neck or sliver, including when the
/// bisector is aligned to an axis (the 70° false positive in the old check).
#[test]
fn zone_check_does_not_call_ordinary_rotated_corners_slivers() -> Result<(), String> {
    for (angle, rotation) in [(45_f64, 0_f64), (60., 17.), (70., 0.), (70., 35.)] {
        let mut s = necked(None);
        let zone = view(&s).zones()[0].id;
        let tip = Point { x_nm: 45_000_000, y_nm: 8_000_000 };
        let flank = |sign: f64| {
            let direction = (rotation + sign * angle / 2.).to_radians();
            Point { x_nm: tip.x_nm + (4_000_000. * direction.cos()).round() as i64, y_nm: tip.y_nm + (4_000_000. * direction.sin()).round() as i64 }
        };
        let points = [tip, flank(-1.), flank(1.)];
        s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone,"points":points,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
        let report = s.check_design(&json!({})).map_err(|e| e.to_string())?;
        for kind in ["zone_sliver", "zone_acute_angle", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
            assert!(report["counts"][kind].is_null(), "{angle}°, rotated {rotation}°: {kind}: {report}");
        }
    }
    Ok(())
}

/// A 20 µm outside chamfer adds a third straight support to the opening scrap,
/// but only trims a broad corner; it doesn't create a surviving narrow feature.
#[test]
fn zone_check_does_not_call_a_chamfered_corner_a_sliver() -> Result<(), String> {
    let mut s = necked(None);
    let zone = view(&s).zones()[0].id;
    let points = [[20_000, 0], [2_000_000, 0], [2_000_000, 2_000_000], [0, 2_000_000], [0, 20_000]]
        .map(|[x, y]| Point { x_nm: 45_000_000 + x, y_nm: 8_000_000 + y });
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone,"points":points,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
    assert_eq!(compute(view(&s))?.zones[0].islands.len(), 1, "the test must check retained copper");
    let report = s.check_design(&json!({"min_track_width_nm":150_000})).map_err(|e| e.to_string())?;
    assert_eq!(report["rules"]["min_track_width_nm"], 150_000, "{report}");
    for kind in ["zone_sliver", "zone_acute_angle", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(report["counts"][kind].is_null(), "{kind}: {report}");
    }
    Ok(())
}

/// Fill a rectangle with real foreign via cuts on the otherwise empty fixture board.
fn zone_with_via_clearances(vias: &[[i64; 2]]) -> Result<Session, String> {
    let mut s = necked(None);
    let zone = view(&s).zones()[0].clone();
    let rows = s.project().ok_or("missing project")?.inspect_net_registry().map_err(|e| e.to_string())?;
    let foreign = rows["nets"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] != json!(zone.net)))
        .map(|row| json!({"kind": "derived", "anchor": row["anchor"]}))
        .ok_or("missing foreign net")?;
    let points = [[44_000_000, 6_000_000], [50_000_000, 6_000_000], [50_000_000, 12_000_000], [44_000_000, 12_000_000]]
        .map(|[x_nm, y_nm]| Point { x_nm, y_nm });
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone.id,"points":points,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
    for &[x_nm, y_nm] in vias {
        let at = Point { x_nm, y_nm };
        let params = json!({"at":at,"target":foreign,"via_diameter_nm":600_000,"via_drill_nm":300_000,"expected_revision":s.revision()});
        s.apply(crate::ADD_VIA, &params).map_err(|e| e.to_string())?;
    }
    Ok(s)
}

/// The convex corners of a merged pair of circular via clearances are ordinary rounding.
#[test]
fn zone_check_does_not_call_overlapping_round_clearances_slivers() -> Result<(), String> {
    // 500 µm clearance radii at an 800 µm pitch leave two ~74° copper corners.
    let s = zone_with_via_clearances(&[[46_000_000, 9_000_000], [46_800_000, 9_000_000]])?;
    let fill = compute(view(&s))?;
    let [island] = fill.zones[0].islands.as_slice() else { return Err("expected one copper island".into()) };
    assert_eq!(island.region.hole_count(), 1, "the two clearances must overlap");
    let report = s.check_design(&json!({"min_track_width_nm":150_000})).map_err(|e| e.to_string())?;
    for kind in ["zone_sliver", "zone_acute_angle", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(report["counts"][kind].is_null(), "{kind}: {report}");
    }
    Ok(())
}

/// A wide circular notch from a via outside the zone introduces no narrow copper.
#[test]
fn zone_check_does_not_call_a_round_clearance_at_an_edge_a_sliver() -> Result<(), String> {
    // Center 100 µm outside the zone: both line/arc intersections are ~102°.
    let s = zone_with_via_clearances(&[[43_900_000, 9_000_000]])?;
    let fill = compute(view(&s))?;
    let [island] = fill.zones[0].islands.as_slice() else { return Err("expected one copper island".into()) };
    assert_eq!(island.region.hole_count(), 0);
    let area = island.region.area().map_err(|e| e.to_string())?.value_nm2;
    assert!(area < 36e12 - 2e11 && area > 36e12 - 4e11, "the via must cut a notch, area {area}");
    let report = s.check_design(&json!({"min_track_width_nm":150_000})).map_err(|e| e.to_string())?;
    for kind in ["zone_sliver", "zone_acute_angle", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(report["counts"][kind].is_null(), "{kind}: {report}");
    }
    Ok(())
}

fn check_round_clearance_web(vias: &[[i64; 2]], holes: usize, web_x_nm: i64) -> Result<(), String> {
    let mut s = zone_with_via_clearances(vias)?;
    let zone = view(&s).zones()[0].clone();
    let fill = compute(view(&s))?;
    let [island] = fill.zones[0].islands.as_slice() else { return Err("expected one connected copper island".into()) };
    assert_eq!(island.region.hole_count(), holes, "clearances must not touch before cleanup");
    let params = json!({"min_track_width_nm":150_000});
    let before = s.check_design(&params).map_err(|e| e.to_string())?;
    assert_eq!(before["counts"]["zone_sliver"], 1, "{before}");
    for kind in ["zone_acute_angle", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(before["counts"][kind].is_null(), "{kind}: {before}");
    }
    let hit = before["violations"].as_array().and_then(|rows| rows.iter().find(|row| row["kind"] == "zone_sliver")).ok_or("missing web sliver")?;
    assert_eq!(hit["items"], json!([zone.id]), "{hit}");
    assert!(hit["at"]["x_nm"].as_i64().is_some_and(|x| (x - web_x_nm).abs() < 75_000), "{hit}");
    assert!(hit["at"]["y_nm"].as_i64().is_some_and(|y| (y - 9_000_000).abs() <= 1_000), "{hit}");

    let options = Options { min_neck_width_nm: Some(150_000), ..zone.options };
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone.id,"options":options,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
    let fill = compute(view(&s))?;
    let [island] = fill.zones[0].islands.as_slice() else { return Err("cleanup must retain one connected copper island".into()) };
    assert_eq!(island.region.hole_count(), holes - 1, "cleanup must join the clearance to the adjacent void");
    let after = s.check_design(&params).map_err(|e| e.to_string())?;
    for kind in ["zone_sliver", "zone_acute_angle", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(after["counts"][kind].is_null(), "{kind}: {after}");
    }
    Ok(())
}

#[test]
fn zone_check_reports_web_between_round_clearances_only_before_cleanup() -> Result<(), String> {
    // 1,100 µm pitch minus two ~500 µm clearance radii leaves a ~100 µm web.
    check_round_clearance_web(&[[46_000_000, 9_000_000], [47_100_000, 9_000_000]], 2, 46_550_000)
}

#[test]
fn zone_check_reports_web_between_round_clearance_and_edge_only_before_cleanup() -> Result<(), String> {
    // Centre 600 µm inside the straight zone edge; the ~500 µm clearance
    // leaves a ~100 µm web without cutting the edge or splitting the plane.
    check_round_clearance_web(&[[44_600_000, 9_000_000]], 1, 44_050_000)
}

/// The same clearance shape can leave acute copper tips when the overlap is small.
#[test]
fn zone_check_reports_acute_round_clearance_tips_only_before_cleanup() -> Result<(), String> {
    // At 980 µm pitch the same clearance radii leave two ~23° copper tips,
    // although the regrowth arc on each tip sweeps well under 150°.
    let mut s = zone_with_via_clearances(&[[46_000_000, 9_000_000], [46_980_000, 9_000_000]])?;
    let zone = view(&s).zones()[0].clone();
    let params = json!({"min_track_width_nm":150_000});
    let before = s.check_design(&params).map_err(|e| e.to_string())?;
    for kind in ["zone_acute_angle", "zone_sliver"] {
        assert_eq!(before["counts"][kind], 2, "{kind}: {before}");
    }
    for kind in ["zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(before["counts"][kind].is_null(), "{kind}: {before}");
    }
    let options = Options { min_neck_width_nm: Some(150_000), ..zone.options };
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone.id,"options":options,"expected_revision":s.revision()})).map_err(|e| e.to_string())?;
    let fill = compute(view(&s))?;
    let [island] = fill.zones[0].islands.as_slice() else { return Err("cleanup must retain one copper island".into()) };
    assert_eq!(island.region.hole_count(), 1, "cleanup must retain the clearance hole");
    let after = s.check_design(&params).map_err(|e| e.to_string())?;
    for kind in ["zone_acute_angle", "zone_sliver", "zone_shape_check_unavailable", "zone_fill_unavailable"] {
        assert!(after["counts"][kind].is_null(), "{kind}: {after}");
    }
    Ok(())
}

/// The parts left after eroding all of a zone's filled material by `distance_nm`.
fn parts_after_erosion(zone: &ZoneFill, distance_nm: i64) -> usize {
    let regions: Vec<_> = zone.islands.iter().map(|island| island.region.clone()).collect();
    Regions::union_all(&regions).unwrap().offset(-distance_nm).unwrap().region_count()
}

/// A 0.1 mm neck disappears with a 0.15 mm minimum neck width and splits the fill in two. The
/// erosion used by neck removal keeps every remaining part, while the same erosion of the fill
/// without the option splits it. Removed pieces are reported, also by the refill command.
#[test]
fn a_neck_narrower_than_the_minimum_width_is_removed_and_reported() {
    // Just under half the 150 µm width, independent of the implementation's erosion distance.
    let erosion = 74_999;
    let kept = compute(view(&necked(None))).unwrap();
    let zone = &kept.zones[0];
    assert_eq!(zone.islands.len(), 1);
    assert!(zone.removed.is_empty());
    assert_eq!(parts_after_erosion(zone, erosion), 2);

    let filled = compute(view(&necked(Some(150_000)))).unwrap();
    let zone = &filled.zones[0];
    assert_eq!(zone.islands.len(), 2);
    assert_eq!(parts_after_erosion(zone, erosion), zone.islands.len());
    for island in &zone.islands {
        let bounds = island.region.bounds_nm().unwrap();
        assert!(bounds[2] - bounds[0] < 10_100_000.0 && bounds[3] - bounds[1] < 10_100_000.0, "{bounds:?}");
    }
    assert!(!zone.removed.is_empty());
    assert_eq!(zone.removed.len(), zone.dropped);
    assert!(zone.removed.iter().all(|removed| removed.reason == RemovalReason::NarrowNeck));
    let neck = zone.removed.iter().find(|removed| removed.bounds_nm[0] < 46_100_000.0 && removed.bounds_nm[2] > 49_900_000.0);
    assert!(neck.is_some_and(|neck| neck.bounds_nm[1] >= 4_949_000.0 && neck.bounds_nm[3] <= 5_051_000.0), "{:?}", zone.removed);
    let removed_area: f64 = zone.removed.iter().map(|removed| removed.area_nm2).sum();
    assert!(removed_area >= 4_000_000.0 * 100_000.0 * 0.99, "{removed_area}");
    let kept_area: f64 = zone.islands.iter().map(|island| island.region.area().unwrap().value_nm2).sum();
    let plain_area = kept.zones[0].islands[0].region.area().unwrap().value_nm2;
    assert!(same_area(kept_area + removed_area, plain_area), "{kept_area} + {removed_area} != {plain_area}");

    let mut s = necked(Some(150_000));
    let target = view(&s).target;
    let inspected = s.execute(super::REFILL_ZONES, &json!({"board":target.board})).unwrap();
    let report = &inspected["zone_fill"]["result"]["zones"][0];
    assert_eq!(report["islands"], 2);
    assert_eq!(report["dropped"], zone.dropped);
    assert!(report["removed"].as_array().unwrap().iter().all(|removed| removed["reason"] == "narrow_neck"));
}

/// A standalone narrow sliver island collapses completely under neck removal without failing
/// the fill: alone in a zone it leaves zero islands and one `narrow_neck` removal, and beside
/// a wider island only the sliver is removed while the wide island survives.
#[test]
fn standalone_narrow_sliver_islands_are_removed_without_failing_the_fill() {
    let build = |outlines: &[[i64; 4]], zone_box: [i64; 4], min_neck_width_nm: Option<i64>| {
        let mut s = routed_fixture();
        super::super::drc::tests::outline(&mut s);
        let outline = view(&s).layers().into_iter().find(|layer| layer.purpose == super::super::setup::LayerPurpose::Outline).unwrap().id;
        let p = |x: i64, y: i64| json!({"x_nm":x,"y_nm":y});
        for &[x0, y0, x1, y1] in outlines {
            s.apply(
                crate::ADD_DRAWING,
                &json!({"layer":outline,"points":[p(x0,y0),p(x1,y0),p(x1,y1),p(x0,y1)],"closed":true,"expected_revision":s.revision()}),
            )
            .unwrap();
        }
        let pad = {
            let line = view(&s).ratsnest().unwrap().lines[0].clone();
            format!("{}:{}", line.from.footprint, line.from.pad.number.as_str())
        };
        let target = view(&s).net_class_target_for_copper(&pad).unwrap().unwrap();
        let layer = copper_layers(&s)[0];
        let [x0, y0, x1, y1] = zone_box;
        let points = [[x0, y0], [x1, y0], [x1, y1], [x0, y1]].map(|[x_nm, y_nm]| Point { x_nm, y_nm });
        let options = Options { connection: Connection::Solid, min_neck_width_nm, ..Options::default() };
        s.apply(ADD_ZONE, &json!({"layer":layer,"target":target,"points":points,"options":options,"expected_revision":s.revision()})).unwrap();
        s
    };

    // Standalone 0.1 mm x 4 mm sliver alone in a zone.
    let single_outline = [[35_000_000, -5_000_000, 65_000_000, 35_000_000]];
    let sliver_box = [36_000_000, 0, 36_100_000, 4_000_000];
    let plain = compute(view(&build(&single_outline, sliver_box, None))).unwrap();
    assert_eq!(plain.zones[0].islands.len(), 1);
    let mut only_sliver = build(&single_outline, sliver_box, Some(150_000));
    let filled = compute(view(&only_sliver)).unwrap();
    let zone = &filled.zones[0];
    assert!(zone.islands.is_empty());
    assert_eq!(zone.dropped, 1);
    assert_eq!(zone.removed.len(), 1);
    assert_eq!(zone.removed[0].reason, RemovalReason::NarrowNeck);
    assert!(same_area(zone.removed[0].area_nm2, 4_000_000.0 * 100_000.0), "{:?}", zone.removed[0]);
    let target = view(&only_sliver).target;
    let inspected = only_sliver.execute(super::REFILL_ZONES, &json!({"board":target.board})).unwrap();
    let report = &inspected["zone_fill"]["result"]["zones"][0];
    assert_eq!(report["islands"], 0);
    assert_eq!(report["dropped"], 1);
    assert_eq!(report["removed"][0]["reason"], "narrow_neck");

    // One zone producing both a wide island and a standalone 0.1 mm x 4 mm sliver island.
    let edge_inset = view(&only_sliver).effective_rules().values.edge_clearance_nm + super::CLEARANCE_RESERVE_NM;
    let split_outlines = [[35_000_000, -5_000_000, 47_000_000, 15_000_000], [50_000_000, -5_000_000, 65_000_000, 15_000_000]];
    let combined_box = [36_000_000, 0, 50_000_000 + edge_inset + 100_000, 4_000_000];
    let plain_both = compute(view(&build(&split_outlines, combined_box, None))).unwrap();
    assert_eq!(plain_both.zones[0].islands.len(), 2);
    let plain_area: f64 = plain_both.zones[0].islands.iter().map(|island| island.region.area().unwrap().value_nm2).sum();
    let mut mixed = build(&split_outlines, combined_box, Some(150_000));
    let filled_both = compute(view(&mixed)).unwrap();
    let zone = &filled_both.zones[0];
    assert_eq!(zone.islands.len(), 1);
    assert_eq!(zone.islands[0].region.contains([40_000_000, 2_000_000]).unwrap(), Some(true));
    assert_eq!(zone.dropped, zone.removed.len());
    assert!(zone.removed.iter().all(|removed| removed.reason == RemovalReason::NarrowNeck));
    let sliver_removed = zone.removed.iter().find(|removed| removed.bounds_nm[0] >= 49_999_000.0);
    assert!(sliver_removed.is_some_and(|removed| same_area(removed.area_nm2, 4_000_000.0 * 100_000.0)), "{:?}", zone.removed);
    let kept_area: f64 = zone.islands.iter().map(|island| island.region.area().unwrap().value_nm2).sum();
    let removed_area: f64 = zone.removed.iter().map(|removed| removed.area_nm2).sum();
    assert!(same_area(kept_area + removed_area, plain_area), "{kept_area} + {removed_area} != {plain_area}");
    let target = view(&mixed).target;
    let inspected = mixed.execute(super::REFILL_ZONES, &json!({"board":target.board})).unwrap();
    let report = &inspected["zone_fill"]["result"]["zones"][0];
    assert_eq!(report["islands"], 1);
    assert_eq!(report["dropped"], zone.dropped);
    assert!(report["removed"].as_array().unwrap().iter().all(|removed| removed["reason"] == "narrow_neck"));
}

/// The opening keeps material exactly as wide as the minimum width: with the width equal to the
/// spoke width, every thermal spoke survives, the fill touches the same copper and connects
/// exactly what it did without the option, before and after a save and reopen. Only corners
/// narrower than the width are removed, and they are reported with their area.
#[test]
fn a_neck_width_equal_to_the_spoke_width_keeps_every_thermal_connection() {
    let plain = fixture(Connection::Thermal, 0);
    let v = view(&plain);
    let plain_fill = compute(v).unwrap();
    let without = v.ratsnest_with_copper(&plain_fill.copper).unwrap().lines;
    assert!(without.len() < v.ratsnest().unwrap().lines.len());
    let touched = |fill: &Fill| fill.zones[0].islands.iter().flat_map(|island| island.contacts.iter().copied()).collect::<BTreeSet<_>>();
    let area = |fill: &Fill| fill.zones[0].islands.iter().map(|island| island.region.area().unwrap().value_nm2).sum::<f64>();

    let mut s = fixture(Connection::Thermal, 0);
    let zone = view(&s).zones()[0].clone();
    let spoke = zone.options.spoke_width_nm;
    let options = Options { min_neck_width_nm: Some(spoke), ..zone.options };
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone.id,"options":options,"expected_revision":s.revision()})).unwrap();
    let v = view(&s);
    let filled = compute(v).unwrap();
    assert!(filled.problems.is_empty(), "{:?}", filled.problems);
    assert_eq!(v.ratsnest_with_copper(&filled.copper).unwrap().lines, without);
    assert_eq!(touched(&filled), touched(&plain_fill));
    let removed = &filled.zones[0].removed;
    assert_eq!(removed.len(), filled.zones[0].dropped);
    assert!(removed.iter().all(|piece| piece.reason == RemovalReason::NarrowNeck && piece.area_nm2 > 0.0), "{removed:?}");
    let removed_area: f64 = removed.iter().map(|piece| piece.area_nm2).sum();
    assert!(area(&filled) < area(&plain_fill));
    assert!(same_area(area(&filled) + removed_area, area(&plain_fill)), "{removed_area}");

    let target = v.target;
    let inspected = s.execute(super::REFILL_ZONES, &json!({"board":target.board})).unwrap();
    let report = &inspected["zone_fill"]["result"]["zones"][0];
    assert_eq!(report["islands"], filled.zones[0].islands.len());
    assert_eq!(report["dropped"], removed.len());

    let saved = crate::persistence::encode_documents(s.snapshot().unwrap()).unwrap();
    let reopened = crate::persistence::decode_documents(&saved).unwrap();
    assert_eq!(reopened.board.zones[0].options.min_neck_width_nm, Some(spoke));
    let target = reopened.board_target().unwrap();
    let v = reopened.board_view(target).unwrap();
    let again = compute(v).unwrap();
    assert_eq!(v.ratsnest_with_copper(&again.copper).unwrap().lines, without);
    assert_eq!(&again.zones[0].removed, removed);
}

/// A 10 mm square with strips of up to eight widths on its right side, each 4 mm long and more
/// than 0.8 mm apart, in order from the bottom.
fn combed(widths: &[i64]) -> Regions {
    let rect = |x0: i64, y0: i64, x1: i64, y1: i64| Regions::polygon(&[[x0, y0], [x1, y0], [x1, y1], [x0, y1]]).unwrap();
    let mut parts = vec![rect(0, 0, 10_000_000, 10_000_000)];
    for (index, width) in widths.iter().enumerate() {
        let y = STRIP_Y[index];
        parts.push(rect(10_000_000, y, 14_000_000, y + width));
    }
    Regions::union_all(&parts).unwrap()
}
/// Strip positions of `combed`, off the window seams of a two-level split of its bounds.
const STRIP_Y: [i64; 8] = [600_000, 1_600_000, 3_000_000, 4_000_000, 5_400_000, 6_400_000, 8_000_000, 9_000_000];

/// Cover distinctly narrow strips and both sides of the authored integer-nm threshold.
fn boundary_widths(width: i64) -> [i64; 5] {
    [width * 2 / 3, width - 1_000, width - 1, width, width + 1]
}

/// The total area of some regions.
fn total_area(regions: &[Regions]) -> f64 {
    regions.iter().map(|region| region.area().unwrap().value_nm2).sum()
}

/// Areas equal within the kernel's accumulated boundary error, far below any strip's area.
fn same_area(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1.0e-6 * a.abs().max(b.abs())
}

/// Test the authored threshold at even, odd and minimum widths without deriving expectations
/// from the implementation radius. Preserve the original flush 149 µm sliver regression.
#[test]
fn opening_removes_only_material_narrower_than_the_width() {
    let min = super::super::track::MIN_WIDTH_NM;
    for width in [150_000, 150_001, min, min + 1] {
        let widths = boundary_widths(width);
        let material = combed(&widths);
        let opened = super::open_fill(&material, &Cuts::new(Vec::new()), material.clone(), width, 0, None).unwrap();
        assert_eq!(opened.islands.len(), 1, "{width}");
        let kept = &opened.islands[0];
        assert!(clip(kept, &material, Operation::Difference).unwrap().is_empty(), "{width}: added copper");
        for (index, strip) in widths.iter().enumerate() {
            let middle = [12_000_000, STRIP_Y[index] + strip / 2];
            let in_kept = kept.contains(middle).unwrap() == Some(true);
            let removed = opened.lost.iter().any(|piece| piece.contains(middle).unwrap() == Some(true));
            assert_ne!(in_kept, removed, "{width}: strip {strip} kept {in_kept} removed {removed}");
            assert_eq!(in_kept, *strip >= width, "{width}: strip {strip}");
        }
        let total = total_area(&opened.islands) + total_area(&opened.lost);
        assert!(same_area(total, material.area().unwrap().value_nm2), "{width}: {total}");
    }

    let rect = |x0: i64, y0: i64, x1: i64, y1: i64| Regions::polygon(&[[x0, y0], [x1, y0], [x1, y1], [x0, y1]]).unwrap();
    let square = rect(0, 0, 10_000_000, 10_000_000);
    let sliver = rect(10_000_000, 0, 14_000_000, 149_000);
    let strip = rect(10_000_000, 5_000_000, 14_000_000, 5_150_000);
    let material = Regions::union_all(&[square, sliver, strip]).unwrap();
    let opened = super::open_fill(&material, &Cuts::new(Vec::new()), material.clone(), 150_000, 0, None).unwrap();
    assert_eq!(opened.islands.len(), 1);
    assert!(clip(&opened.islands[0], &material, Operation::Difference).unwrap().is_empty());
    assert_eq!(opened.islands[0].contains([13_900_000, 5_075_000]).unwrap(), Some(true));
    assert_eq!(opened.islands[0].contains([13_900_000, 74_000]).unwrap(), Some(false));
    assert!(opened.lost.iter().any(|piece| piece.contains([13_900_000, 74_000]).unwrap() == Some(true)));
    let total = total_area(&opened.islands) + total_area(&opened.lost);
    assert!(same_area(total, material.area().unwrap().value_nm2), "{total}");
}

/// A pinch much narrower than the width splits the fill even when it is far shorter than the
/// width: two squares 1.5 µm apart, joined by a 10 µm wide bridge, open into two islands at a
/// 150 µm width, and the bridge is reported removed.
#[test]
fn a_short_pinch_narrower_than_the_width_splits_the_fill() {
    let rect = |x0: i64, y0: i64, x1: i64, y1: i64| Regions::polygon(&[[x0, y0], [x1, y0], [x1, y1], [x0, y1]]).unwrap();
    for gap in [1_500, 15_000] {
        let left = rect(0, 0, 10_000_000, 10_000_000);
        let right = rect(10_000_000 + gap, 0, 20_000_000 + gap, 10_000_000);
        let bridge = rect(9_999_000, 5_000_000, 10_001_000 + gap, 5_010_000);
        let material = Regions::union_all(&[left, right, bridge]).unwrap();
        assert_eq!(material.region_count(), 1);
        let opened = super::open_fill(&material, &Cuts::new(Vec::new()), material.clone(), 150_000, 0, None).unwrap();
        assert_eq!(opened.islands.len(), 2, "{gap}");
        let middle = [10_000_000 + gap / 2, 5_005_000];
        assert!(opened.islands.iter().all(|island| island.contains(middle).unwrap() == Some(false)), "{gap}");
        assert!(opened.lost.iter().any(|piece| piece.contains(middle).unwrap() == Some(true)), "{gap}");
        for island in &opened.islands {
            assert!(clip(island, &material, Operation::Difference).unwrap().is_empty(), "{gap}: added copper");
        }
        let total = total_area(&opened.islands) + total_area(&opened.lost);
        assert!(same_area(total, material.area().unwrap().value_nm2), "{gap}: {total}");
    }
}

/// Opening in windows, as for an island over the kernel's budget, gives the same kept and
/// removed material as opening the island whole, with each removed piece reported once.
#[test]
fn windowed_opening_matches_the_whole_island() {
    let width = 150_000;
    let material = combed(&boundary_widths(width));
    let cuts = Cuts::new(Vec::new());
    let whole = super::open_fill(&material, &cuts, material.clone(), width, 0, None).unwrap();
    let windowed = super::open_fill(&material, &cuts, material.clone(), width, 2, None).unwrap();
    assert_eq!(windowed.islands.len(), whole.islands.len());
    assert_eq!(windowed.lost.len(), whole.lost.len());
    assert!(same_area(total_area(&windowed.islands), total_area(&whole.islands)));
    assert!(same_area(total_area(&windowed.lost), total_area(&whole.lost)));
    assert!(clip(&windowed.islands[0], &material, Operation::Difference).unwrap().is_empty());
    let canceled = AtomicBool::new(true);
    assert!(super::open_fill(&material, &cuts, material.clone(), width, 2, Some(&canceled)).is_err());
}

/// The neck width is saved only while a zone uses it, raising the board header lazily to
/// `pcbcraft-board/74`; boards without a neck width keep `pcbcraft-board/59`, omission means
/// off, and an explicit null is refused. It reopens exactly, with the island policy or alone,
/// returns to format 59 when cleared, and is refused in every earlier format.
#[test]
fn neck_width_storage_round_trips_and_is_validated() {
    use crate::persistence::{decode_documents, encode_documents, test_board_path};
    let plain = encode_documents(necked(None).snapshot().unwrap()).unwrap();
    let plain_path = test_board_path(&plain);
    let plain_board: serde_json::Value = serde_json::from_slice(&plain[&plain_path]).unwrap();
    assert_eq!(plain_board["format"], "pcbcraft-board/59");
    assert!(plain_board["zones"][0]["options"].get("min_neck_width_nm").is_none());
    let reopened = decode_documents(&plain).unwrap();
    assert_eq!(reopened.board.zones[0].options.min_neck_width_nm, None);
    assert_eq!(encode_documents(reopened).unwrap(), plain);

    let mut s = necked(Some(150_000));
    let saved = encode_documents(s.snapshot().unwrap()).unwrap();
    let path = test_board_path(&saved);
    let board: serde_json::Value = serde_json::from_slice(&saved[&path]).unwrap();
    assert_eq!(board["format"], "pcbcraft-board/74");
    assert_eq!(board["zones"][0]["options"]["min_neck_width_nm"], 150_000);
    assert_eq!(board["zones"][0]["options"]["remove_unconnected_islands"], false);
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(reopened.board.zones[0].options.min_neck_width_nm, Some(150_000));
    assert_eq!(encode_documents(reopened).unwrap(), saved);

    let zone = view(&s).zones()[0].clone();
    let options = Options { remove_unconnected_islands: true, ..zone.options };
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone.id,"options":options,"expected_revision":s.revision()})).unwrap();
    let both = encode_documents(s.snapshot().unwrap()).unwrap();
    let both_path = test_board_path(&both);
    let both_board: serde_json::Value = serde_json::from_slice(&both[&both_path]).unwrap();
    assert_eq!(both_board["format"], "pcbcraft-board/74");
    assert_eq!(both_board["zones"][0]["options"]["min_neck_width_nm"], 150_000);
    assert_eq!(both_board["zones"][0]["options"]["remove_unconnected_islands"], true);
    let reopened = decode_documents(&both).unwrap();
    assert_eq!(reopened.board.zones[0].options, options);
    assert_eq!(encode_documents(reopened).unwrap(), both);

    // Clearing the last neck width returns the saved header to format 59.
    let cleared = Options { min_neck_width_nm: None, ..options };
    s.apply(super::super::zones::SET_ZONE, &json!({"zone":zone.id,"options":cleared,"expected_revision":s.revision()})).unwrap();
    let after_clear = encode_documents(s.snapshot().unwrap()).unwrap();
    let after_clear_board: serde_json::Value = serde_json::from_slice(&after_clear[&test_board_path(&after_clear)]).unwrap();
    assert_eq!(after_clear_board["format"], "pcbcraft-board/59");
    assert!(after_clear_board["zones"][0]["options"].get("min_neck_width_nm").is_none());

    // Filled silkscreen drawings (format 62) and neck widths (format 74) coexist cleanly:
    // format 74 retains filled drawings, format 62 still refuses min_neck_width_nm, and
    // clearing the last neck width returns the saved header to format 62.
    let mut filled = necked(Some(150_000));
    let silk = view(&filled)
        .layers()
        .into_iter()
        .find(|layer| layer.purpose == super::super::setup::LayerPurpose::Silkscreen && layer.side == Some(super::super::setup::Side::Front))
        .unwrap()
        .id;
    let silk_poly = [[0, 0], [2_000_000, 0], [2_000_000, 2_000_000], [0, 2_000_000]].map(|[x_nm, y_nm]| Point { x_nm, y_nm });
    filled
        .apply(crate::ADD_DRAWING, &json!({"layer":silk,"points":silk_poly,"closed":true,"filled":true,"expected_revision":filled.revision()}))
        .unwrap();
    let filled_74 = encode_documents(filled.snapshot().unwrap()).unwrap();
    let filled_path = test_board_path(&filled_74);
    let mut filled_board: serde_json::Value = serde_json::from_slice(&filled_74[&filled_path]).unwrap();
    assert_eq!(filled_board["format"], "pcbcraft-board/74");
    assert_eq!(encode_documents(decode_documents(&filled_74).unwrap()).unwrap(), filled_74);
    filled_board["format"] = json!("pcbcraft-board/62");
    let mut filled_62 = filled_74.clone();
    filled_62.insert(filled_path, serde_json::to_vec(&filled_board).unwrap());
    assert!(decode_documents(&filled_62).unwrap_err().contains("min_neck_width_nm requires board format pcbcraft-board/74"));
    let filled_zone = view(&filled).zones()[0].clone();
    let filled_cleared = Options { min_neck_width_nm: None, ..filled_zone.options };
    filled
        .apply(super::super::zones::SET_ZONE, &json!({"zone":filled_zone.id,"options":filled_cleared,"expected_revision":filled.revision()}))
        .unwrap();
    let back_to_62 = encode_documents(filled.snapshot().unwrap()).unwrap();
    let back_to_62_board: serde_json::Value = serde_json::from_slice(&back_to_62[&test_board_path(&back_to_62)]).unwrap();
    assert_eq!(back_to_62_board["format"], "pcbcraft-board/62");
    assert_eq!(encode_documents(decode_documents(&back_to_62).unwrap()).unwrap(), back_to_62);

    // Authored zone holes (format 63) and neck widths (format 74) coexist cleanly:
    // format 74 retains nonempty holes and refuses empty holes, format 63 refuses
    // min_neck_width_nm and requires a zone hole, and clearing the last neck width
    // returns the saved header to format 63.
    let mut holed = necked(Some(150_000));
    let holed_zone = view(&holed).zones()[0].clone();
    let hole =
        [[38_000_000, 2_000_000], [42_000_000, 2_000_000], [42_000_000, 6_000_000], [38_000_000, 6_000_000]].map(|[x_nm, y_nm]| Point { x_nm, y_nm });
    holed.apply(super::super::zones::SET_ZONE, &json!({"zone":holed_zone.id,"holes":[hole],"expected_revision":holed.revision()})).unwrap();
    let holed_74 = encode_documents(holed.snapshot().unwrap()).unwrap();
    let holed_path = test_board_path(&holed_74);
    let mut holed_board: serde_json::Value = serde_json::from_slice(&holed_74[&holed_path]).unwrap();
    assert_eq!(holed_board["format"], "pcbcraft-board/74");
    assert_eq!(encode_documents(decode_documents(&holed_74).unwrap()).unwrap(), holed_74);
    let mut empty_holes_74 = holed_74.clone();
    let mut empty_holes_board = holed_board.clone();
    empty_holes_board["zones"][0]["holes"] = json!([]);
    empty_holes_74.insert(holed_path.clone(), serde_json::to_vec(&empty_holes_board).unwrap());
    assert!(decode_documents(&empty_holes_74).unwrap_err().contains("zone holes require board format 63"));
    holed_board["format"] = json!("pcbcraft-board/63");
    let mut holed_63 = holed_74.clone();
    holed_63.insert(holed_path, serde_json::to_vec(&holed_board).unwrap());
    assert!(decode_documents(&holed_63).unwrap_err().contains("min_neck_width_nm requires board format pcbcraft-board/74"));
    let holed_cleared = Options { min_neck_width_nm: None, ..holed_zone.options };
    holed.apply(super::super::zones::SET_ZONE, &json!({"zone":holed_zone.id,"options":holed_cleared,"expected_revision":holed.revision()})).unwrap();
    let back_to_63 = encode_documents(holed.snapshot().unwrap()).unwrap();
    let back_to_63_board: serde_json::Value = serde_json::from_slice(&back_to_63[&test_board_path(&back_to_63)]).unwrap();
    assert_eq!(back_to_63_board["format"], "pcbcraft-board/63");
    assert_eq!(encode_documents(decode_documents(&back_to_63).unwrap()).unwrap(), back_to_63);
    let mut plain_63 = plain.clone();
    let mut plain_63_board = plain_board.clone();
    plain_63_board["format"] = json!("pcbcraft-board/63");
    plain_63.insert(plain_path.clone(), serde_json::to_vec(&plain_63_board).unwrap());
    assert!(decode_documents(&plain_63).unwrap_err().contains("board format 63 requires an authored zone hole"));

    // Copper-pour keepouts (format 64) and neck widths (format 74) coexist cleanly:
    // format 74 retains nonempty pour_keepouts and refuses empty pour_keepouts, format 64
    // refuses min_neck_width_nm and requires a pour keepout, and clearing the last neck width
    // returns the saved header to format 64.
    let mut keepout_project = (*necked(Some(150_000)).snapshot().unwrap()).clone();
    let keepout_layer = keepout_project.board.zones[0].layer;
    std::sync::Arc::make_mut(&mut keepout_project.board).pour_keepouts.push(super::super::zones::PourKeepout {
        name: "antenna-clear".into(),
        layers: vec![keepout_layer],
        points: [[38_000_000, 2_000_000], [42_000_000, 2_000_000], [42_000_000, 6_000_000], [38_000_000, 6_000_000]]
            .map(|[x_nm, y_nm]| Point { x_nm, y_nm })
            .to_vec(),
        holes: Vec::new(),
    });
    let keepout_74 = encode_documents(std::sync::Arc::new(keepout_project.clone())).unwrap();
    let keepout_path = test_board_path(&keepout_74);
    let mut keepout_board: serde_json::Value = serde_json::from_slice(&keepout_74[&keepout_path]).unwrap();
    assert_eq!(keepout_board["format"], "pcbcraft-board/74");
    assert_eq!(encode_documents(decode_documents(&keepout_74).unwrap()).unwrap(), keepout_74);
    let mut empty_keepout_74 = keepout_74.clone();
    let mut empty_keepout_board = keepout_board.clone();
    empty_keepout_board["pour_keepouts"] = json!([]);
    empty_keepout_74.insert(keepout_path.clone(), serde_json::to_vec(&empty_keepout_board).unwrap());
    assert!(decode_documents(&empty_keepout_74).unwrap_err().contains("nonempty pour_keepouts array"));
    keepout_board["format"] = json!("pcbcraft-board/64");
    let mut keepout_64 = keepout_74.clone();
    keepout_64.insert(keepout_path, serde_json::to_vec(&keepout_board).unwrap());
    assert!(decode_documents(&keepout_64).unwrap_err().contains("min_neck_width_nm requires board format pcbcraft-board/74"));
    std::sync::Arc::make_mut(&mut keepout_project.board).zones[0].options.min_neck_width_nm = None;
    let back_to_64 = encode_documents(std::sync::Arc::new(keepout_project)).unwrap();
    let back_to_64_board: serde_json::Value = serde_json::from_slice(&back_to_64[&test_board_path(&back_to_64)]).unwrap();
    assert_eq!(back_to_64_board["format"], "pcbcraft-board/64");
    assert_eq!(encode_documents(decode_documents(&back_to_64).unwrap()).unwrap(), back_to_64);
    let mut plain_64 = plain.clone();
    let mut plain_64_board = plain_board.clone();
    plain_64_board["format"] = json!("pcbcraft-board/64");
    plain_64.insert(plain_path.clone(), serde_json::to_vec(&plain_64_board).unwrap());
    assert!(decode_documents(&plain_64).unwrap_err().contains("format 64 requires a pour keepout"));

    for format in ["pcbcraft-board/61", "pcbcraft-board/60", "pcbcraft-board/59", "pcbcraft-board/43"] {
        let mut older = saved.clone();
        let mut older_board = board.clone();
        older_board["format"] = json!(format);
        older.insert(path.clone(), serde_json::to_vec(&older_board).unwrap());
        assert!(decode_documents(&older).unwrap_err().contains("forbidden in earlier formats"), "{format}");
    }
    for format in ["pcbcraft-board/61", "pcbcraft-board/60", "pcbcraft-board/59"] {
        let mut older = saved.clone();
        let mut older_board = board.clone();
        older_board["format"] = json!(format);
        older.insert(path.clone(), serde_json::to_vec(&older_board).unwrap());
        assert!(decode_documents(&older).unwrap_err().contains("min_neck_width_nm requires board format pcbcraft-board/74"), "{format}");
    }

    // Format 74 still requires the explicit island policy field.
    let mut missing_island = saved.clone();
    let mut missing_island_board = board.clone();
    missing_island_board["zones"][0]["options"].as_object_mut().unwrap().remove("remove_unconnected_islands");
    missing_island.insert(path.clone(), serde_json::to_vec(&missing_island_board).unwrap());
    assert!(decode_documents(&missing_island).unwrap_err().contains("required in pcbcraft-board/59"));

    // A format 74 board with no neck width opens cleanly and saves back as format 59.
    let mut raised = plain.clone();
    let mut raised_board = plain_board;
    raised_board["format"] = json!("pcbcraft-board/74");
    raised.insert(plain_path, serde_json::to_vec(&raised_board).unwrap());
    let reopened = decode_documents(&raised).unwrap();
    assert_eq!(reopened.board.zones[0].options.min_neck_width_nm, None);
    assert_eq!(encode_documents(reopened).unwrap(), plain);

    let mut null = saved.clone();
    let mut null_board = board.clone();
    null_board["zones"][0]["options"]["min_neck_width_nm"] = serde_json::Value::Null;
    null.insert(path.clone(), serde_json::to_vec(&null_board).unwrap());
    assert!(decode_documents(&null).is_err());
    let mut narrow = saved;
    let mut narrow_board = board;
    narrow_board["zones"][0]["options"]["min_neck_width_nm"] = json!(9_999);
    narrow.insert(path, serde_json::to_vec(&narrow_board).unwrap());
    assert!(decode_documents(&narrow).is_err());

    let defaults = Options::default();
    assert!(Options { min_neck_width_nm: Some(9_999), ..defaults.clone() }.validate().is_err());
    assert!(Options { min_neck_width_nm: Some(defaults.spoke_width_nm + 1), ..defaults.clone() }.validate().is_err());
    assert!(Options { min_neck_width_nm: Some(defaults.spoke_width_nm), ..defaults.clone() }.validate().is_ok());
    assert!(Options { connection: Connection::Solid, min_neck_width_nm: Some(1_000_000), ..defaults }.validate().is_ok());
}
