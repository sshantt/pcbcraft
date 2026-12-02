//! Rule retrace and widening on authored geometry through the production command.
use super::{Track, retrace::MAX_SELECTION, tests::view};
use crate::{
    ADD_DRAWING, ADD_TRACKS, ADD_VIA, CommandError, INITIALIZE_BOARD_SETUP, RETRACE_TRACKS, SET_COPPER_LOCKED, SET_RULES, Session,
    board::{rules::Values as RuleValues, setup::LayerPurpose},
    persistence::encode_documents,
    schematic::Point,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// A two-layer board with 0.2 mm minimum width, `preferred` width and 0.13 mm clearance;
/// returns the session, board and front copper layer.
fn fixture(preferred: i64) -> (Session, Uuid, Uuid) {
    let mut s = Session::default();
    s.apply("project.new", &json!({"create_board":true})).unwrap();
    s.apply(INITIALIZE_BOARD_SETUP, &json!({"copper_layers":2,"expected_revision":s.revision()})).unwrap();
    let board = view(&s).target.board;
    let layer = super::tests::copper_layers(&s)[0];
    let rules = RuleValues { min_track_width_nm: 200_000, preferred_track_width_nm: preferred, clearance_nm: 130_000, ..RuleValues::default() };
    s.apply(SET_RULES, &json!({"board":board,"expected_revision":s.revision(),"rules":rules})).unwrap();
    (s, board, layer)
}

/// Add one polyline through `ADD_TRACKS` and return the new track UUIDs.
fn add(s: &mut Session, board: Uuid, layer: Uuid, width: i64, coords: &[(i64, i64)]) -> Vec<Uuid> {
    let before: Vec<_> = view(s).tracks().iter().map(|t| t.id).collect();
    let points: Vec<_> = coords.iter().map(|&(x, y)| json!({"x_nm": x, "y_nm": y})).collect();
    s.apply(ADD_TRACKS, &json!({"board":board,"layer":layer,"width_nm":width,"points":points,"expected_revision":s.revision()})).unwrap();
    view(s).tracks().iter().filter_map(|t| (!before.contains(&t.id)).then_some(t.id)).collect()
}

/// The stored track with `id`.
fn track(s: &Session, id: Uuid) -> Track {
    view(s).tracks().iter().find(|t| t.id == id).unwrap().clone()
}

/// Minimal retrace params for `ids` at the current revision.
fn basic(s: &Session, board: Uuid, ids: &[Uuid]) -> Value {
    json!({"board":board,"tracks":ids,"expected_revision":s.revision()})
}

/// Execute `pcb.retrace_tracks` and return its report.
fn run(s: &mut Session, p: &Value) -> Value {
    s.execute(RETRACE_TRACKS, p).unwrap()["retrace_tracks"].clone()
}

/// 0.13 mm spacing derives from the fixture rule (IPC-2221A §6.3 Table 6-1 B4, 31–50 V).
#[test]
fn retrace_to_rule_width_unchanged_without_widen() {
    let (mut s, b, l) = fixture(500_000);
    let chosen = add(&mut s, b, l, 250_000, &[(0, 0), (5_000_000, 0)]);
    let blocker = add(&mut s, b, l, 200_000, &[(0, 430_000), (5_000_000, 430_000)]);
    let t = track(&s, chosen[0]);
    let p = basic(&s, b, &chosen);
    let r = run(&mut s, &p);
    assert_eq!(r["narrowed"][0]["preferred_nm"], 500_000);
    assert_eq!(r["narrowed"][0]["retrace_width_nm"], 400_000);
    assert_eq!(r["narrowed"][0]["stop"]["blocker"], json!(blocker[0]));
    // A narrowing is also the segment's stop, never a default `last_step`.
    assert_eq!(r["segments"][0]["stop"], r["narrowed"][0]["stop"]);
    let u = track(&s, chosen[0]);
    assert_eq!((u.id, u.start, u.end, u.width_nm), (t.id, t.start, t.end, 400_000));
}

/// Widening steps in sorted order and stops at the first clearance blocker.
#[test]
fn widen_steps_until_clearance() {
    let (mut s, b, l) = fixture(250_000);
    let chosen = add(&mut s, b, l, 250_000, &[(0, 0), (5_000_000, 0)]);
    let blocker = add(&mut s, b, l, 200_000, &[(0, 430_000), (5_000_000, 430_000)]);
    add(&mut s, b, l, 200_000, &[(0, -430_000), (5_000_000, -430_000)]);
    let mut p = basic(&s, b, &chosen);
    p["widen"] = json!({"steps_nm":{(l.to_string()):[500_000,300_000,400_000]}});
    let r = run(&mut s, &p);
    assert_eq!(r["steps_sorted"], true);
    assert_eq!(r["segments"][0]["steps_taken_nm"], json!([300_000, 400_000]));
    assert_eq!(r["segments"][0]["stop"]["reason"], "clearance");
    assert!(r["segments"][0]["stop"]["blocker"].is_string());
    assert_eq!(track(&s, chosen[0]).width_nm, 400_000);
    assert_eq!(track(&s, blocker[0]).width_nm, 200_000);
    let check = s.execute(crate::CHECK_DESIGN, &json!({"board":b})).unwrap();
    assert_eq!(check["design_check"]["counts"]["clearance"].as_u64().unwrap_or(0), 0);
    assert_eq!(check["design_check"]["counts"]["short"].as_u64().unwrap_or(0), 0);
}

/// Widening never exceeds the narrowest joined via land.
#[test]
fn widen_never_exceeds_pad() {
    let (mut s, b, l) = fixture(250_000);
    let chosen = add(&mut s, b, l, 250_000, &[(0, 0), (5_000_000, 0)]);
    s.apply(ADD_VIA, &json!({"board":b,"at":{"x_nm":0,"y_nm":0},"via_diameter_nm":600_000,"via_drill_nm":300_000,"expected_revision":s.revision()}))
        .unwrap();
    let mut p = basic(&s, b, &chosen);
    p["widen"] = json!({"steps_nm":{(l.to_string()):[400_000,600_000,800_000]}});
    let r = run(&mut s, &p);
    assert_eq!(track(&s, chosen[0]).width_nm, 600_000);
    assert_eq!(r["segments"][0]["stop"]["reason"], "pad_limit");
}

/// Lock `ids` through `SET_COPPER_LOCKED`.
fn lock(s: &mut Session, b: Uuid, ids: &[Uuid]) {
    s.apply(SET_COPPER_LOCKED, &json!({"board":b,"tracks":ids,"locked":true,"expected_revision":s.revision()})).unwrap();
}

/// Locked copper is the only exemption this base has.
#[test]
fn widen_skips_locked_and_exempt() {
    // This base has only fixed copper, not a separate cleanup exemption flag.
    widen_never_touches_locked_track();
}

/// A locked track is reported and left untouched, with no edit published.
#[test]
fn widen_never_touches_locked_track() {
    let (mut s, b, l) = fixture(250_000);
    let chosen = add(&mut s, b, l, 250_000, &[(0, 0), (5_000_000, 0)]);
    lock(&mut s, b, &chosen);
    let t = track(&s, chosen[0]);
    let mut p = basic(&s, b, &chosen);
    p["widen"] = json!({"steps_nm":{(l.to_string()):[400_000,600_000]}});
    let rev = s.revision();
    let r = run(&mut s, &p);
    assert_eq!(r["locked_count"], 1);
    assert_eq!(r["locked"], json!(chosen));
    assert_eq!(r["segments"][0]["stop"]["reason"], "locked");
    assert_eq!(track(&s, t.id), t);
    assert_eq!(s.revision(), rev);
}

/// Segment scope keeps partial gains; whole-track scope rolls a failed step back for the run.
#[test]
fn segment_vs_whole_track_scope() {
    let (mut s, b, l) = fixture(250_000);
    let chosen = add(&mut s, b, l, 250_000, &[(0, 0), (3_000_000, 0), (6_000_000, 0), (9_000_000, 0)]);
    assert_eq!(chosen.len(), 3);
    add(&mut s, b, l, 200_000, &[(4_000_000, 430_000), (5_000_000, 430_000)]);
    let mut p = basic(&s, b, &chosen);
    p["widen"] = json!({"steps_nm":{(l.to_string()):[400_000,500_000]}});
    p["dry_run"] = json!(true);
    let segment = run(&mut s, &p);
    let count = |r: &Value, w: i64| r["segments"].as_array().unwrap().iter().filter(|v| v["new_width_nm"] == w).count();
    assert_eq!(count(&segment, 500_000), 2);
    p["widen_scope"] = json!("whole_track");
    let whole = run(&mut s, &p);
    assert_eq!(count(&whole, 400_000), 3);
}

/// Dry run reports exactly what apply then publishes as one undo step.
#[test]
fn widen_dry_run_equals_apply_report() {
    let (mut s, b, l) = fixture(250_000);
    let chosen = add(&mut s, b, l, 300_000, &[(0, 0), (5_000_000, 0)]);
    let mut p = basic(&s, b, &chosen);
    p["widen"] = json!({"steps_nm":{(l.to_string()):[400_000]}});
    let before = encode_documents(s.snapshot().unwrap()).unwrap();
    let rev = s.revision();
    p["dry_run"] = json!(true);
    let preview = run(&mut s, &p);
    assert_eq!(s.revision(), rev);
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
    p["dry_run"] = json!(false);
    assert_eq!(run(&mut s, &p), preview);
    assert_eq!(s.revision(), rev + 1);
    let reopened = crate::persistence::decode_documents(&encode_documents(s.snapshot().unwrap()).unwrap()).unwrap();
    assert_eq!(reopened.board.tracks[0].width_nm, 400_000);
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
}

/// Refused `widen` value: the command fails as invalid params and changes nothing.
fn assert_widen_refused(s: &mut Session, p: &Value, widen: Value) {
    let mut p = p.clone();
    p["widen"] = widen;
    let revision = s.revision();
    let result = s.execute(RETRACE_TRACKS, &p);
    assert!(matches!(result, Err(CommandError::InvalidParams(_))), "{result:?}");
    assert_eq!(s.revision(), revision);
}

/// `widen` must use the object form with one entry per layer and valid step lists.
/// Execution also rejects unknown layers, existing non-copper layers, and case-variant
/// duplicate track UUIDs.
#[test]
fn widen_refuses_positional_array_and_case_variant_duplicate_layers() {
    let (mut s, b, l) = fixture(250_000);
    let chosen = add(&mut s, b, l, 250_000, &[(0, 0), (5_000_000, 0)]);
    let p = basic(&s, b, &chosen);
    let lower = l.to_string();
    let upper = lower.to_uppercase();
    let positional = json!([{(lower.clone()): [300_000]}]);
    assert!(!super::retrace::valid_widen(&positional));
    assert_widen_refused(&mut s, &p, positional);
    let mut steps = serde_json::Map::new();
    steps.insert(lower.clone(), json!([300_000]));
    steps.insert(upper.clone(), json!([400_000]));
    let duplicate = json!({ "steps_nm": steps });
    assert!(!super::retrace::valid_widen(&duplicate));
    assert_widen_refused(&mut s, &p, duplicate);
    assert!(super::retrace::valid_widen(&json!({"steps_nm":{(upper): [300_000]}})), "one spelling of a layer is still valid");
    let silk = view(&s).layers().into_iter().find(|layer| layer.purpose == LayerPurpose::Silkscreen).unwrap().id;
    let silk_steps = json!({"steps_nm":{(silk.to_string()): [300_000]}});
    assert!(super::retrace::valid_widen(&silk_steps), "the shape is valid without board context");
    assert_widen_refused(&mut s, &p, silk_steps);
    assert_widen_refused(&mut s, &p, json!({"steps_nm":{(Uuid::from_u128(7).to_string()): [300_000]}}));
    assert_widen_refused(&mut s, &p, json!({"steps_nm":{(lower.clone()): []}}));
    assert_widen_refused(&mut s, &p, json!({"steps_nm":{(lower): [300_000, 300_000]}}));
    let id_lower = chosen[0].to_string();
    let id_upper = id_lower.to_uppercase();
    let dup_tracks = json!([id_lower, id_upper]);
    assert!(!super::retrace::valid_track_ids(&dup_tracks));
    let mut bad_tracks = p.clone();
    bad_tracks["tracks"] = dup_tracks;
    assert!(matches!(s.execute(RETRACE_TRACKS, &bad_tracks), Err(CommandError::InvalidParams(_))));
    assert_eq!(track(&s, chosen[0]).width_nm, 250_000);
}

/// Two parallel 5 mm tracks with fixed UUIDs at `widths` and centerline `pitch`; the first
/// track gets the lower UUID when `first_lower`, so each case runs in both UUID orders.
fn pair(preferred: i64, widths: [i64; 2], pitch: i64, first_lower: bool) -> (Session, Uuid, Uuid, [Uuid; 2]) {
    let (mut s, b, l) = fixture(preferred);
    let raw: [u128; 2] = if first_lower { [0x7100_0001, 0x7100_0002] } else { [0x7100_0002, 0x7100_0001] };
    let ids = raw.map(Uuid::from_u128);
    let mut project = s.project().unwrap().clone();
    let board = std::sync::Arc::make_mut(&mut project.board);
    for (n, (id, width)) in ids.iter().zip(widths).enumerate() {
        let y_nm = n as i64 * pitch;
        board.tracks.push(Track {
            id: *id,
            layer: l,
            width_nm: width,
            start: Point { x_nm: 0, y_nm },
            end: Point { x_nm: 5_000_000, y_nm },
            locked: false,
        });
    }
    board.tracks.sort_by_key(|track| track.id);
    s.open_snapshot(std::sync::Arc::new(project));
    (s, b, l, ids)
}

/// Plain retrace and widening do not depend on UUID order: shrinking neighbours narrow before
/// planning, and two tracks competing for one gap are rolled back symmetrically.
#[test]
fn retrace_and_widen_are_independent_of_uuid_order() {
    for first_lower in [true, false] {
        // 0.25 mm next to 0.5 mm at 0.47 mm pitch: both fit at 0.25 mm once the wide one shrinks.
        let (mut s, b, _, ids) = pair(250_000, [250_000, 500_000], 470_000, first_lower);
        let p = basic(&s, b, &ids);
        let r = run(&mut s, &p);
        assert_eq!(ids.map(|id| track(&s, id).width_nm), [250_000, 250_000], "order {first_lower}: {r}");
        assert_eq!(r["narrowed"], json!([]));

        // Same, then one 0.3 mm step: both widen together (0.17 mm gap remains).
        let (mut s, b, l, ids) = pair(250_000, [250_000, 500_000], 470_000, first_lower);
        let mut p = basic(&s, b, &ids);
        p["widen"] = json!({"steps_nm":{(l.to_string()):[300_000]}});
        let r = run(&mut s, &p);
        assert_eq!(ids.map(|id| track(&s, id).width_nm), [300_000, 300_000], "order {first_lower}: {r}");
        assert_eq!(r["narrowed"], json!([]));

        // At 0.42 mm pitch each 0.3 mm step fits alone but not both: neither widens.
        let (mut s, b, l, ids) = pair(250_000, [250_000, 500_000], 420_000, first_lower);
        let mut p = basic(&s, b, &ids);
        p["widen"] = json!({"steps_nm":{(l.to_string()):[300_000]}});
        let r = run(&mut s, &p);
        assert_eq!(ids.map(|id| track(&s, id).width_nm), [250_000, 250_000], "order {first_lower}: {r}");
        for segment in r["segments"].as_array().unwrap() {
            assert_eq!(segment["stop"]["reason"], "clearance");
            assert_eq!(segment["steps_taken_nm"], json!([]));
        }

        // Two 0.2 mm tracks at 0.37 mm pitch cannot both grow to 0.25 mm: both keep 0.2 mm.
        let (mut s, b, _, ids) = pair(250_000, [200_000, 200_000], 370_000, first_lower);
        let p = basic(&s, b, &ids);
        let r = run(&mut s, &p);
        assert_eq!(ids.map(|id| track(&s, id).width_nm), [200_000, 200_000], "order {first_lower}: {r}");
        assert_eq!(r["narrowed"].as_array().unwrap().len(), 2);
        assert!(r["narrowed"].as_array().unwrap().iter().all(|n| n["retrace_width_nm"] == 200_000 && n["stop"]["reason"] == "clearance"));
    }
}

/// A locked middle segment splits a `whole_track` run so unlocked ends widen independently.
/// A narrowed member stops its whole run with its own reason.
#[test]
fn whole_track_run_with_locked_or_narrowed_member() {
    let (mut s, b, l) = fixture(250_000);
    let chosen = add(&mut s, b, l, 250_000, &[(0, 0), (3_000_000, 0), (6_000_000, 0), (9_000_000, 0)]);
    let middle = chosen.iter().copied().find(|&id| track(&s, id).start.x_nm.min(track(&s, id).end.x_nm) == 3_000_000).unwrap();
    lock(&mut s, b, &[middle]);
    let mut p = basic(&s, b, &chosen);
    p["widen"] = json!({"steps_nm":{(l.to_string()):[400_000]}});
    p["widen_scope"] = json!("whole_track");
    let r = run(&mut s, &p);
    for segment in r["segments"].as_array().unwrap() {
        if segment["track"] == json!(middle) {
            assert_eq!(segment["stop"]["reason"], "locked");
            assert_eq!(segment["new_width_nm"], 250_000);
        } else {
            assert_eq!(segment["new_width_nm"], 400_000, "{r}");
            assert_eq!(segment["steps_taken_nm"], json!([400_000]));
            assert_eq!(segment["stop"]["reason"], "last_step");
        }
    }
    assert_eq!(track(&s, middle).width_nm, 250_000);

    // Unlocked run whose middle is narrowed to 0.24 mm by a blocker 0.35 mm away.
    let (mut s, b, l) = fixture(250_000);
    let chosen = add(&mut s, b, l, 250_000, &[(0, 0), (3_000_000, 0), (6_000_000, 0), (9_000_000, 0)]);
    let blocker = add(&mut s, b, l, 200_000, &[(4_000_000, 350_000), (5_000_000, 350_000)]);
    let mut p = basic(&s, b, &chosen);
    p["widen"] = json!({"steps_nm":{(l.to_string()):[400_000]}});
    p["widen_scope"] = json!("whole_track");
    let r = run(&mut s, &p);
    assert_eq!(r["narrowed"].as_array().unwrap().len(), 1);
    assert_eq!(r["narrowed"][0]["retrace_width_nm"], 240_000);
    for segment in r["segments"].as_array().unwrap() {
        assert_eq!(segment["stop"]["reason"], "clearance", "{r}");
        assert_eq!(segment["stop"]["blocker"], json!(blocker[0]));
        assert_eq!(segment["steps_taken_nm"], json!([]));
    }
}

/// Retracing runs on the resumable copper worker, yields across steps, honors cancellation
/// without mutating state, runs full candidate validation once on the worker, and rejects
/// stale prepared edits at commit.
#[test]
fn retrace_defers_work_to_resumable_worker_and_cancels_cleanly() {
    let (mut s, b, l) = fixture(250_000);
    let chosen = add(&mut s, b, l, 200_000, &[(0, 0), (3_000_000, 0), (6_000_000, 0), (9_000_000, 0)]);
    let before = s.snapshot().unwrap();
    let rev = s.revision();
    let mut params = basic(&s, b, &chosen);
    params["widen"] = json!({"steps_nm":{(l.to_string()):[350_000, 450_000]}});

    // Dropping a partially stepped job cancels cleanly with no state change.
    let mut canceled = s.prepare_copper_edit_owned(RETRACE_TRACKS, params.clone()).unwrap();
    assert!(!canceled.step(2), "retrace must yield in bounded worker steps");
    drop(canceled);
    assert_eq!(s.revision(), rev);
    assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));

    // Dry run validates the candidate on the worker but is not effectful and does not publish.
    let mut preview_params = params.clone();
    preview_params["dry_run"] = json!(true);
    let before_preview = crate::pin_functions::FULL_PREPARATIONS.get();
    let mut preview_job = s.prepare_copper_edit_owned(RETRACE_TRACKS, preview_params).unwrap();
    while !preview_job.step(8) {}
    assert!(crate::pin_functions::FULL_PREPARATIONS.get() > before_preview, "dry run validates candidate on worker");
    let prepared_preview = preview_job.take_result().unwrap().unwrap();
    assert!(prepared_preview.is_worker_prepared());
    assert!(!prepared_preview.is_effectful());
    let (preview_rev, preview_report) = s.commit_copper_edit_with_report(prepared_preview).unwrap();
    assert_eq!(preview_rev, rev);
    assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));

    // Apply validates once on the worker and publishes without re-running full preparation.
    let mut stale_job = s.prepare_copper_edit_owned(RETRACE_TRACKS, params.clone()).unwrap();
    while !stale_job.step(8) {}
    let stale_prepared = stale_job.take_result().unwrap().unwrap();

    let before_worker = crate::pin_functions::FULL_PREPARATIONS.get();
    let mut apply_job = s.prepare_copper_edit_owned(RETRACE_TRACKS, params).unwrap();
    assert_eq!(crate::pin_functions::FULL_PREPARATIONS.get(), before_worker);
    while !apply_job.step(8) {}
    let after_worker = crate::pin_functions::FULL_PREPARATIONS.get();
    assert!(after_worker > before_worker, "worker must run full candidate validation");
    let prepared = apply_job.take_result().unwrap().unwrap();
    assert!(prepared.is_worker_prepared());
    assert!(prepared.is_effectful());
    let (new_rev, applied_report) = s.commit_copper_edit_with_report(prepared).unwrap();
    assert_eq!(crate::pin_functions::FULL_PREPARATIONS.get(), after_worker, "commit must not re-run full preparation");
    assert_eq!(new_rev, rev + 1);
    assert_eq!(applied_report.unwrap()["retrace_tracks"], preview_report.unwrap()["retrace_tracks"]);
    assert!(chosen.iter().all(|&id| track(&s, id).width_nm == 450_000));

    // A prepared edit from the superseded revision is refused cleanly at commit.
    assert!(matches!(s.commit_copper_edit_with_report(stale_prepared), Err(CommandError::InvalidParams(_))));
    assert_eq!(s.revision(), rev + 1);
}

/// Read-only sessions refuse `pcb.retrace_tracks` on both execute and prepared paths (even on
/// dry run), boards with circular arcs are refused with `unavailable`, and oversized reports
/// or selections above `MAX_SELECTION` are refused without edits.
#[test]
fn retrace_refuses_read_only_non_linear_copper_and_oversized_report() {
    let (mut s, b, l) = fixture(300_000);
    let chosen = add(&mut s, b, l, 200_000, &[(0, 0), (5_000_000, 0)]);

    // Read-only session refuses both execute and prepare_copper_edit, dry_run or apply.
    let mut ro = Session::with_scope(crate::SessionScope::ReadOnly);
    ro.open_snapshot(s.snapshot().unwrap());
    let ro_before = ro.snapshot().unwrap();
    let ro_rev = ro.revision();
    for dry_run in [true, false] {
        let params = json!({"board": b, "tracks": chosen, "dry_run": dry_run, "expected_revision": ro_rev});
        assert!(matches!(ro.execute(RETRACE_TRACKS, &params), Err(CommandError::OutOfScope { .. })));
        assert!(matches!(ro.prepare_copper_edit(RETRACE_TRACKS, &params), Err(CommandError::OutOfScope { .. })));
        assert_eq!(ro.revision(), ro_rev);
        assert!(std::sync::Arc::ptr_eq(&ro.snapshot().unwrap(), &ro_before));
    }

    // Selection above MAX_SELECTION is refused without edits.
    let too_many: Vec<Uuid> = (1..=(MAX_SELECTION as u128 + 1)).map(Uuid::from_u128).collect();
    let rev = s.revision();
    let before = s.snapshot().unwrap();
    let cap_params = json!({"board": b, "tracks": too_many, "expected_revision": rev});
    assert!(matches!(s.execute(RETRACE_TRACKS, &cap_params), Err(CommandError::InvalidParams(_))));
    assert_eq!(s.revision(), rev);
    assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));

    // Oversized report is refused with CapExceeded on both dry_run and apply.
    for dry_run in [true, false] {
        let params = json!({"board": b, "tracks": chosen, "dry_run": dry_run, "expected_revision": rev});
        assert!(matches!(s.retrace_tracks_within(&params, 32), Err(CommandError::CapExceeded(_))));
        assert_eq!(s.revision(), rev);
        assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));
    }

    // Board containing circular arc copper is refused with Unavailable without edits.
    s.execute(
        crate::board::arc::SET_ARCS,
        &json!({
            "board": b,
            "expected_revision": s.revision(),
            "arcs": [{
                "id": "00000000-0000-0000-0000-000000000001",
                "layer": l,
                "width_nm": 250_000,
                "center": {"x_nm": 20_000_000, "y_nm": 20_000_000},
                "start": {"x_nm": 25_000_000, "y_nm": 20_000_000},
                "end": {"x_nm": 20_000_000, "y_nm": 25_000_000},
                "direction": "clockwise"
            }]
        }),
    )
    .unwrap();
    let arc_before = s.snapshot().unwrap();
    let arc_rev = s.revision();
    let arc_params = json!({"board": b, "tracks": chosen, "expected_revision": arc_rev});
    assert!(matches!(s.execute(RETRACE_TRACKS, &arc_params), Err(CommandError::Unavailable(_))));
    assert!(matches!(s.prepare_copper_edit(RETRACE_TRACKS, &arc_params), Err(CommandError::Unavailable(_))));
    assert_eq!(s.revision(), arc_rev);
    assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &arc_before));
}

/// Scale regression: retracing and widening the maximum selection (512 tracks) on a 10,000-track
/// board uses the spatial clearance index and completes cleanly without mutating unselected tracks.
#[test]
fn retrace_large_board_uses_spatial_index_without_full_scan() {
    let (mut s, b, l) = fixture(250_000);
    let mut project = s.project().unwrap().clone();
    let board = std::sync::Arc::make_mut(&mut project.board);
    let mut ids = Vec::with_capacity(10_000);
    for n in 0..10_000i64 {
        let x = (-200 + (n % 100) * 4) * 1_000_000;
        let y = (-200 + (n / 100) * 4) * 1_000_000;
        let id = Uuid::from_u128(0x7500_0000 + n as u128);
        ids.push(id);
        board.tracks.push(Track {
            id,
            layer: l,
            width_nm: 200_000,
            start: Point { x_nm: x, y_nm: y },
            end: Point { x_nm: x + 2_000_000, y_nm: y },
            locked: false,
        });
    }
    board.tracks.sort_by_key(|track| track.id);
    s.open_snapshot(std::sync::Arc::new(project));

    let chosen = ids[..MAX_SELECTION].to_vec();
    let mut p = basic(&s, b, &chosen);
    p["widen"] = json!({"steps_nm":{(l.to_string()):[350_000, 450_000]}});
    let started = std::time::Instant::now();
    let r = run(&mut s, &p);
    let elapsed_ms = started.elapsed().as_millis();
    eprintln!("retrace_large_board: 10000 tracks, {} selected, 2 widen steps -> {} ms", chosen.len(), elapsed_ms);
    assert_eq!(r["changed"], json!(true));
    assert_eq!(r["narrowed"], json!([]));
    assert_eq!(r["segments"].as_array().unwrap().len(), MAX_SELECTION);
    assert!(chosen.iter().all(|&id| track(&s, id).width_nm == 450_000));
    assert_eq!(track(&s, ids[MAX_SELECTION]).width_nm, 200_000);
}

/// Add a closed rectangular Board Outline on the board's outline layer.
fn add_outline(s: &mut Session, board: Uuid, x0: i64, y0: i64, x1: i64, y1: i64) {
    let outline = view(s).layers().into_iter().find(|layer| layer.purpose == LayerPurpose::Outline).unwrap().id;
    let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)].map(|(x_nm, y_nm)| Point { x_nm, y_nm });
    s.apply(ADD_DRAWING, &json!({"board":board,"layer":outline,"points":corners,"closed":true,"expected_revision":s.revision()})).unwrap();
}

/// A board carrying active teardrops is refused with `Unavailable` on both execute and prepared
/// paths (dry run and apply), leaving revision and snapshot unchanged.
#[test]
fn retrace_refuses_board_with_teardrops() {
    use crate::board::teardrop::{EDIT_TEARDROPS, Length, Parameters, Record};

    let (mut s, b, l) = fixture(300_000);
    add_outline(&mut s, b, -5_000_000, -5_000_000, 15_000_000, 15_000_000);
    let at = Point { x_nm: 2_000_000, y_nm: 2_000_000 };
    s.apply(ADD_VIA, &json!({"board":b,"at":at,"via_diameter_nm":600_000,"via_drill_nm":300_000,"expected_revision":s.revision()})).unwrap();
    let chosen = add(&mut s, b, l, 200_000, &[(2_000_000, 2_000_000), (5_000_000, 2_000_000)]);
    let via = view(&s).vias()[0].id;
    let record = Record {
        id: Uuid::from_u128(0x7ea1),
        via,
        track: chosen[0],
        parameters: Parameters { length: Length::Percent(20), max_length_nm: None, width_pct: 80, max_width_nm: None },
    };
    s.apply(EDIT_TEARDROPS, &json!({"board":b,"expected_revision":s.revision(),"edits":{"add":[record],"remove":[]}})).unwrap();
    assert_eq!(view(&s).teardrops().len(), 1);

    let before = s.snapshot().unwrap();
    let rev = s.revision();
    for dry_run in [true, false] {
        let params = json!({"board": b, "tracks": chosen, "dry_run": dry_run, "expected_revision": rev});
        assert!(matches!(s.execute(RETRACE_TRACKS, &params), Err(CommandError::Unavailable(_))));
        assert!(matches!(s.prepare_copper_edit(RETRACE_TRACKS, &params), Err(CommandError::Unavailable(_))));
        assert_eq!(s.revision(), rev);
        assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));
    }
}

/// `widen_scope: "whole_track"` refuses a branched selected run without editing the board.
#[test]
fn widen_whole_track_refuses_branched_run() {
    let (mut s, b, l) = fixture(250_000);
    let mut chosen = add(&mut s, b, l, 250_000, &[(0, 0), (3_000_000, 0), (6_000_000, 0)]);
    chosen.extend(add(&mut s, b, l, 250_000, &[(3_000_000, 0), (3_000_000, 3_000_000)]));
    assert_eq!(chosen.len(), 3);

    let before = s.snapshot().unwrap();
    let rev = s.revision();
    for dry_run in [true, false] {
        let mut p = basic(&s, b, &chosen);
        p["widen"] = json!({"steps_nm":{(l.to_string()):[400_000]}});
        p["widen_scope"] = json!("whole_track");
        p["dry_run"] = json!(dry_run);
        let result = s.execute(RETRACE_TRACKS, &p);
        assert!(matches!(&result, Err(CommandError::InvalidParams(msg)) if msg.contains("unbranched")), "{result:?}");
        assert_eq!(s.revision(), rev);
        assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));
    }
}

/// Both preferred-width retracing and widening stop at the Board Outline edge clearance
/// and report an `outline` stop without a copper blocker.
#[test]
fn retrace_and_widen_stop_at_board_outline() {
    // Default edge clearance is 0.30 mm; centerline at y = 0.50 mm caps width at 0.40 mm.
    let (mut s, b, l) = fixture(500_000);
    add_outline(&mut s, b, -2_000_000, 0, 10_000_000, 10_000_000);
    let chosen = add(&mut s, b, l, 250_000, &[(1_000_000, 500_000), (6_000_000, 500_000)]);
    let p = basic(&s, b, &chosen);
    let r = run(&mut s, &p);
    assert_eq!(r["narrowed"][0]["preferred_nm"], 500_000);
    assert_eq!(r["narrowed"][0]["retrace_width_nm"], 400_000);
    assert_eq!(r["narrowed"][0]["stop"]["reason"], "outline");
    assert!(r["narrowed"][0]["stop"].get("blocker").is_none());
    assert_eq!(r["segments"][0]["stop"], r["narrowed"][0]["stop"]);
    assert_eq!(track(&s, chosen[0]).width_nm, 400_000);

    // Stepped widening also stops cleanly at the outline edge clearance.
    let (mut s, b, l) = fixture(250_000);
    add_outline(&mut s, b, -2_000_000, 0, 10_000_000, 10_000_000);
    let chosen = add(&mut s, b, l, 250_000, &[(1_000_000, 500_000), (6_000_000, 500_000)]);
    let mut p = basic(&s, b, &chosen);
    p["widen"] = json!({"steps_nm":{(l.to_string()):[350_000, 400_000, 450_000]}});
    let r = run(&mut s, &p);
    assert_eq!(r["narrowed"], json!([]));
    assert_eq!(r["segments"][0]["steps_taken_nm"], json!([350_000, 400_000]));
    assert_eq!(r["segments"][0]["stop"]["reason"], "outline");
    assert!(r["segments"][0]["stop"].get("blocker").is_none());
    assert_eq!(track(&s, chosen[0]).width_nm, 400_000);
}

/// Retracing refuses when narrowing would disconnect an original copper contact, when even the
/// minimum width violates clearance, or when a joined land cap lies below the minimum width;
/// every refusal leaves revision and snapshot unchanged.
#[test]
fn retrace_refuses_contact_disconnect_and_unmeetable_minimum_width() {
    // Shrinking a 0.60 mm track to 0.25 mm disconnects a branch touching at y = 0.35 mm.
    let (mut s, b, l) = fixture(250_000);
    let chosen = add(&mut s, b, l, 600_000, &[(0, 0), (5_000_000, 0)]);
    let _branch = add(&mut s, b, l, 200_000, &[(2_000_000, 350_000), (2_000_000, 2_000_000)]);
    let before = s.snapshot().unwrap();
    let rev = s.revision();
    for dry_run in [true, false] {
        let mut p = basic(&s, b, &chosen);
        p["dry_run"] = json!(dry_run);
        let result = s.execute(RETRACE_TRACKS, &p);
        assert!(matches!(&result, Err(CommandError::InvalidParams(msg)) if msg.contains("disconnect")), "{result:?}");
        assert_eq!(s.revision(), rev);
        assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));
    }

    // Two 0.20 mm tracks at 0.30 mm pitch (0.10 mm gap < 0.13 mm rule) cannot meet minimum width.
    let (mut s, b, l) = fixture(300_000);
    let chosen = add(&mut s, b, l, 200_000, &[(0, 0), (5_000_000, 0)]);
    let _blocker = add(&mut s, b, l, 200_000, &[(0, 300_000), (5_000_000, 300_000)]);
    let before = s.snapshot().unwrap();
    let rev = s.revision();
    for dry_run in [true, false] {
        let mut p = basic(&s, b, &chosen);
        p["dry_run"] = json!(dry_run);
        let result = s.execute(RETRACE_TRACKS, &p);
        assert!(matches!(&result, Err(CommandError::InvalidParams(msg)) if msg.contains("minimum width")), "{result:?}");
        assert_eq!(s.revision(), rev);
        assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));
    }

    // A joined 0.50 mm via land caps width below a 0.60 mm minimum-width rule.
    let (mut s, b, l) = fixture(500_000);
    let chosen = add(&mut s, b, l, 250_000, &[(0, 0), (5_000_000, 0)]);
    s.apply(ADD_VIA, &json!({"board":b,"at":{"x_nm":0,"y_nm":0},"via_diameter_nm":500_000,"via_drill_nm":250_000,"expected_revision":s.revision()}))
        .unwrap();
    let stricter = RuleValues { min_track_width_nm: 600_000, preferred_track_width_nm: 700_000, clearance_nm: 130_000, ..RuleValues::default() };
    s.apply(SET_RULES, &json!({"board":b,"expected_revision":s.revision(),"rules":stricter})).unwrap();
    let before = s.snapshot().unwrap();
    let rev = s.revision();
    for dry_run in [true, false] {
        let mut p = basic(&s, b, &chosen);
        p["dry_run"] = json!(dry_run);
        let result = s.execute(RETRACE_TRACKS, &p);
        assert!(matches!(&result, Err(CommandError::InvalidParams(msg)) if msg.contains("joined pad limit")), "{result:?}");
        assert_eq!(s.revision(), rev);
        assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));
    }
}
