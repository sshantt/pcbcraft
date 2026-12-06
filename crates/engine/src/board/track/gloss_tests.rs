//! Pull-tight track gloss regressions on boards built through the shared production commands.
use super::*;
use crate::{
    CHECK_DESIGN, SET_RULES,
    board::route::Posture,
    persistence::{decode_documents, encode_documents},
};

const MM: i64 = 1_000_000;
/// IPC-2221A §6.3 Table 6-1, column B4 (external conductors, permanent polymer coating,
/// 31–50 V DC or AC peak): minimum conductor spacing 0.13 mm (130,000 nm).
const IPC_2221A_B4_50V_SPACING_NM: i64 = 130_000;

/// Board point from nanometre coordinates.
fn at(x_nm: i64, y_nm: i64) -> Point {
    Point { x_nm, y_nm }
}

/// The fixture's addressed board identity.
fn board(session: &Session) -> Uuid {
    session.project().unwrap().board_target().unwrap().board
}

/// Every track on the board, in stored (UUID) order.
fn all_tracks(session: &Session) -> Vec<Uuid> {
    tests::view(session).tracks().iter().map(|track| track.id).collect()
}

/// Add one polyline of tracks through the shared `ADD_TRACKS` command.
fn add(session: &mut Session, layer: Uuid, width_nm: i64, points: &[Point]) {
    session.apply(ADD_TRACKS, &json!({"layer": layer, "width_nm": width_nm, "points": points, "expected_revision": session.revision()})).unwrap();
}

/// Run `GLOSS_TRACKS` on the selected tracks and return its `gloss_tracks` report, checking
/// that the reported revision matches the session.
fn gloss(session: &mut Session, tracks: &[Uuid], strength: &str, dry_run: bool) -> Value {
    let params = json!({
        "board": board(session),
        "tracks": tracks,
        "scope": "selected",
        "strength": strength,
        "dry_run": dry_run,
        "expected_revision": session.revision(),
    });
    let result = session.execute(GLOSS_TRACKS, &params).unwrap();
    assert_eq!(result["revision"], session.revision());
    result["gloss_tracks"].clone()
}

/// DRC omits kinds without findings; malformed reports must still fail the test.
fn assert_clearance_and_short_clean(session: &mut Session) {
    let report = session.execute(CHECK_DESIGN, &json!({"board": board(session)})).unwrap();
    let counts = report["design_check"]["counts"].as_object().expect("design check must report counts");
    for kind in ["clearance", "short"] {
        if let Some(count) = counts.get(kind) {
            assert_eq!(count.as_u64(), Some(0), "expected no {kind} findings: {counts:?}");
        }
    }
}

/// Done test: pull-tight gloss shortens a U-shaped detour fixture built through shared
/// commands, keeps DRC clean under IPC-2221A §6.3 Table 6-1 (B4, 31–50 V: 0.13 mm) spacing,
/// is idempotent on repeat, undoes in one step, and survives save/reopen.
#[test]
fn gloss_reduces_length_on_detour_fixture_and_keeps_drc_clean() {
    let mut s = tests::routed_fixture();
    let rules = crate::board::rules::Values { clearance_nm: IPC_2221A_B4_50V_SPACING_NM, ..tests::view(&s).effective_rules().values };
    s.apply(SET_RULES, &json!({"board": board(&s), "rules": rules, "expected_revision": s.revision()})).unwrap();
    let front = tests::copper_layers(&s)[0];
    let p0 = at(0, 10 * MM);
    let p1 = at(0, 14 * MM);
    let p2 = at(6 * MM, 14 * MM);
    let p3 = at(6 * MM, 10 * MM);
    add(&mut s, front, DEFAULT_WIDTH_NM, &[p0, p1, p2, p3]);
    let before_bytes = encode_documents(s.snapshot().unwrap()).unwrap();
    let tracks = all_tracks(&s);
    assert_eq!(tracks.len(), 3);
    let rev_before = s.revision();

    let report = gloss(&mut s, &tracks, "strong", false);
    assert_eq!(s.revision(), rev_before + 1, "one gloss is one undoable edit");
    assert_eq!(report["changed"], true);
    assert_eq!(report["dry_run"], false);
    assert_eq!(report["scope"], "selected");
    assert_eq!(report["strength"], "strong");
    assert!(report["length_after_nm"].as_u64().unwrap() < report["length_before_nm"].as_u64().unwrap());
    assert_eq!(report["length_before_nm"], 14 * MM as u64);
    assert_eq!(report["length_after_nm"], 6 * MM as u64);
    assert_eq!(report["corners_before"], 2);
    assert_eq!(report["corners_after"], 0);

    let after_tracks = tests::view(&s).tracks().to_vec();
    assert_eq!(after_tracks.len(), 1);
    assert_eq!(after_tracks[0].id, tracks[0], "lowest UUID survives");
    assert!(Posture::Diagonal.allows(after_tracks[0].start, after_tracks[0].end));

    assert_clearance_and_short_clean(&mut s);

    // Idempotence: glossing a second time changes nothing and leaves revision intact.
    let rev_glossed = s.revision();
    let repeat = gloss(&mut s, &[after_tracks[0].id], "strong", false);
    assert_eq!(repeat["changed"], false);
    assert_eq!(s.revision(), rev_glossed);

    // Save/reopen preserves glossed copper.
    let saved = encode_documents(s.snapshot().unwrap()).unwrap();
    let reopened = decode_documents(&saved).unwrap();
    assert_eq!(reopened.board.tracks, after_tracks);

    // One undo restores the exact pre-gloss board.
    s.apply("edit.undo", &json!({})).unwrap();
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before_bytes);
}

/// Homotopy preservation: when an obstacle via sits inside a U-shaped detour, gloss must NOT
/// jump across the via to the other side, even though a straight line below it would be clear.
/// Instead it chamfers both 90° corners to 45° diagonals on the same side of the via.
#[test]
fn gloss_stays_in_same_homotopy_class_around_obstacle_via() {
    let mut s = tests::routed_fixture();
    let rules = crate::board::rules::Values { clearance_nm: IPC_2221A_B4_50V_SPACING_NM, ..tests::view(&s).effective_rules().values };
    s.apply(SET_RULES, &json!({"board": board(&s), "rules": rules, "expected_revision": s.revision()})).unwrap();
    let front = tests::copper_layers(&s)[0];
    // Detour goes above y = 10 mm up to y = 14 mm across x = 0..8 mm.
    let p0 = at(0, 10 * MM);
    let p1 = at(0, 14 * MM);
    let p2 = at(8 * MM, 14 * MM);
    let p3 = at(8 * MM, 10 * MM);
    add(&mut s, front, DEFAULT_WIDTH_NM, &[p0, p1, p2, p3]);
    // Obstacle via strictly inside the detour box at (4 mm, 11.5 mm), well clear of y = 10 mm.
    s.apply(
        ADD_VIA,
        &json!({
            "board": board(&s),
            "at": at(4 * MM, 11_500_000),
            "via_diameter_nm": DEFAULT_VIA_DIAMETER_NM,
            "via_drill_nm": DEFAULT_VIA_DRILL_NM,
            "expected_revision": s.revision(),
        }),
    )
    .unwrap();
    let tracks = all_tracks(&s);
    let report = gloss(&mut s, &tracks, "strong", false);
    assert_eq!(report["changed"], true);
    assert!(report["length_after_nm"].as_u64().unwrap() < report["length_before_nm"].as_u64().unwrap());

    let after = tests::view(&s).tracks().to_vec();
    // Every surviving segment must stay above the obstacle via (max y >= 14 mm on the top run),
    // proving the route did not jump across the via to y = 10 mm.
    assert!(after.len() >= 2, "must not collapse straight across the obstacle via: {after:?}");
    let max_y = after.iter().flat_map(|t| [t.start.y_nm, t.end.y_nm]).max().unwrap();
    assert!(max_y > 11_500_000, "route must stay on the upper side of the obstacle via: {after:?}");
    assert!(after.iter().all(|t| Posture::Diagonal.allows(t.start, t.end)), "all glossed segments keep 45° posture: {after:?}");

    assert_clearance_and_short_clean(&mut s);
}

/// Strength levels: `off` merges collinear segments without moving corners; `weak` smooths
/// local 2-segment corners; `strong` collapses multi-corner detours.
#[test]
fn gloss_strength_levels_off_weak_and_strong() {
    let mut s = tests::routed_fixture();
    let front = tests::copper_layers(&s)[0];
    // Collinear split on first leg + 90° corner + U detour.
    add(&mut s, front, DEFAULT_WIDTH_NM, &[at(0, 10 * MM), at(0, 12 * MM), at(0, 14 * MM), at(6 * MM, 14 * MM), at(6 * MM, 10 * MM)]);
    let tracks = all_tracks(&s);
    assert_eq!(tracks.len(), 4);

    // Off: only merges the collinear (0,10)->(0,12)->(0,14) run; length stays 14 mm.
    let off = gloss(&mut s, &tracks, "off", true);
    assert_eq!(off["changed"], true);
    assert_eq!(off["length_before_nm"], 14 * MM as u64);
    assert_eq!(off["length_after_nm"], 14 * MM as u64);
    assert_eq!(off["removed"].as_array().unwrap().len(), 1);

    // Weak: smooths local 2-segment corners (length strictly shorter than 14 mm, still > 6 mm or collapsed in stages).
    let weak = gloss(&mut s, &tracks, "weak", true);
    assert_eq!(weak["changed"], true);
    assert!(weak["length_after_nm"].as_u64().unwrap() < 14 * MM as u64);

    // Strong: collapses the full U-detour directly to 6 mm.
    let strong = gloss(&mut s, &tracks, "strong", true);
    assert_eq!(strong["changed"], true);
    assert_eq!(strong["length_after_nm"], 6 * MM as u64);
    assert_eq!(strong["corners_after"], 0);
}

/// Locked segments are skipped and reported in `locked`; T-junctions stay pinned.
#[test]
fn gloss_preserves_locked_tracks_and_junctions() {
    let mut s = tests::routed_fixture();
    let front = tests::copper_layers(&s)[0];
    add(&mut s, front, DEFAULT_WIDTH_NM, &[at(0, 10 * MM), at(0, 14 * MM), at(6 * MM, 14 * MM), at(6 * MM, 10 * MM)]);
    let tracks = all_tracks(&s);
    // Locate the physical middle leg; record order is UUID order, not stroke order.
    let middle = tests::view(&s).tracks().iter().find(|track| track.start.y_nm == 14 * MM && track.end.y_nm == 14 * MM).unwrap().id;
    s.apply(SET_COPPER_LOCKED, &json!({"board": board(&s), "tracks": [middle], "locked": true, "expected_revision": s.revision()})).unwrap();
    let locked = tests::view(&s).tracks().iter().find(|track| track.id == middle).unwrap().clone();
    let report = gloss(&mut s, &tracks, "strong", false);
    assert_eq!(report["locked"], json!([middle]));
    assert_eq!(report["changed"], false);
    assert_eq!(all_tracks(&s), tracks);
    assert_eq!(tests::view(&s).tracks().iter().find(|track| track.id == middle), Some(&locked));

    // Unlock and add a T-branch at (0, 14 mm) so that corner is pinned by a junction.
    s.apply(SET_COPPER_LOCKED, &json!({"board": board(&s), "tracks": [middle], "locked": false, "expected_revision": s.revision()})).unwrap();
    add(&mut s, front, DEFAULT_WIDTH_NM, &[at(0, 14 * MM), at(-3 * MM, 14 * MM)]);
    let report = gloss(&mut s, &tracks, "strong", false);
    // Corner at (0, 14 mm) is pinned by the T-branch, while corner at (6, 14 mm) can still chamfer!
    assert_eq!(report["changed"], true);
    let remaining = tests::view(&s).tracks().to_vec();
    let touches_junction = remaining.iter().filter(|t| t.start == at(0, 14 * MM) || t.end == at(0, 14 * MM)).count();
    assert_eq!(touches_junction, 3, "T-junction at (0, 14 mm) must remain pinned");
}

/// An unselected branch ending in the middle of a stroke is a physical attachment,
/// even though its endpoint does not appear in the selected chain's vertex list.
#[test]
fn gloss_preserves_midspan_branch_island() {
    let mut s = tests::routed_fixture();
    let front = tests::copper_layers(&s)[0];
    add(&mut s, front, DEFAULT_WIDTH_NM, &[at(0, 10 * MM), at(0, 14 * MM), at(6 * MM, 14 * MM), at(6 * MM, 10 * MM)]);
    let selected = all_tracks(&s);
    add(&mut s, front, DEFAULT_WIDTH_NM, &[at(3 * MM, 14 * MM), at(3 * MM, 17 * MM)]);
    let branch = all_tracks(&s).into_iter().find(|id| !selected.contains(id)).unwrap();
    let assert_one_island = |s: &Session| {
        let copper = tests::view(s).copper().unwrap();
        assert_eq!(copper.tracks.len(), 4);
        assert!(selected.iter().all(|id| copper.tracks[id] == copper.tracks[&branch]));
    };
    assert_one_island(&s);
    let before = tests::view(&s).tracks().to_vec();
    let revision = s.revision();
    assert_eq!(gloss(&mut s, &selected, "strong", false)["changed"], false);
    assert_eq!(s.revision(), revision);
    assert_eq!(tests::view(&s).tracks(), before);
    assert_one_island(&s);
}

/// Open `count` disjoint two-segment elbows with fixed UUIDs on the front copper layer:
/// already-optimal 45° elbows when `already_optimal`, otherwise 90° elbows that gloss shortens.
fn disjoint_elbow_fixture(count: i64, already_optimal: bool) -> Session {
    let mut s = tests::routed_fixture();
    let front = tests::copper_layers(&s)[0];
    let mut project = s.project().unwrap().clone();
    let b = std::sync::Arc::make_mut(&mut project.board);
    for n in 0..count {
        let x = (-320 + (n % 64) * 10) * MM;
        let y = (60 + (n / 64) * 10) * MM;
        let points =
            if already_optimal { [at(x, y), at(x + MM, y + MM), at(x + 2 * MM, y + MM)] } else { [at(x, y), at(x, y + MM), at(x + MM, y + MM)] };
        for (i, leg) in points.windows(2).enumerate() {
            b.tracks.push(Track {
                id: Uuid::from_u128(0x5400_0000 + n as u128 * 2 + i as u128),
                layer: front,
                width_nm: DEFAULT_WIDTH_NM,
                start: leg[0],
                end: leg[1],
                locked: false,
            });
        }
    }
    s.open_snapshot(std::sync::Arc::new(project));
    s
}

/// Open nested U-detours in a chosen UUID order: inner `(0,10)-(0,14)-(10,14)-(10,10)` mm
/// and outer `(-2,12)-(-2,16)-(12,16)-(12,12)` mm. The outer shortcut is blocked until the
/// inner detour has shortened.
fn nested_detour_fixture(outer_first: bool) -> Session {
    let mut s = tests::routed_fixture();
    let rules = crate::board::rules::Values { clearance_nm: IPC_2221A_B4_50V_SPACING_NM, ..tests::view(&s).effective_rules().values };
    s.apply(SET_RULES, &json!({"board": board(&s), "rules": rules, "expected_revision": s.revision()})).unwrap();
    let front = tests::copper_layers(&s)[0];
    let mut project = s.project().unwrap().clone();
    let b = std::sync::Arc::make_mut(&mut project.board);
    let inner = [at(0, 10 * MM), at(0, 14 * MM), at(10 * MM, 14 * MM), at(10 * MM, 10 * MM)];
    let outer = [at(-2 * MM, 12 * MM), at(-2 * MM, 16 * MM), at(12 * MM, 16 * MM), at(12 * MM, 12 * MM)];
    let order = if outer_first { [outer, inner] } else { [inner, outer] };
    for (base, points) in [0x6100_0000u128, 0x6200_0000u128].into_iter().zip(order) {
        for (i, leg) in points.windows(2).enumerate() {
            b.tracks.push(Track {
                id: Uuid::from_u128(base + i as u128),
                layer: front,
                width_nm: DEFAULT_WIDTH_NM,
                start: leg[0],
                end: leg[1],
                locked: false,
            });
        }
    }
    s.open_snapshot(std::sync::Arc::new(project));
    s
}

/// Regression: the inner-first case must ignore removed inner sources in the same sweep;
/// outer-first must revisit the blocked chain. Both converge in one command, with one undo.
/// A truncated search must refuse without publishing any intermediate copper.
#[test]
fn gloss_nested_detours_shorten_in_one_call_and_repeat_is_noop() {
    for outer_first in [false, true] {
        let mut s = nested_detour_fixture(outer_first);
        let selected = all_tracks(&s);
        assert_eq!(selected.len(), 6);
        let before = s.snapshot().unwrap();
        let revision = s.revision();
        let params = json!({"board": board(&s), "tracks": selected, "strength": "strong", "expected_revision": revision, "dry_run": !outer_first});
        let bounded = s.gloss_tracks_with_limits(&params, GLOSS_REPORT_MAX_BYTES, 2);
        let mut preview = if outer_first {
            // Both sweeps change copper, but there is no budget left to confirm stability.
            let err = bounded.unwrap_err();
            assert!(matches!(err, CommandError::CapExceeded(message) if message.contains("did not converge within 2 sweeps")));
            assert_eq!(s.revision(), revision);
            assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));
            gloss(&mut s, &selected, "strong", true)
        } else {
            // Both chains must change in the first sweep; the second confirms stability.
            bounded.unwrap()["gloss_tracks"].clone()
        };
        assert_eq!(s.revision(), revision);
        assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));
        let first = gloss(&mut s, &selected, "strong", false);
        assert_eq!(s.revision(), revision + 1);
        preview["dry_run"] = json!(false);
        assert_eq!(preview, first, "dry run must preview the final sweep result");
        assert_eq!(first["changed"], true);
        assert_eq!(first["length_before_nm"], 40 * MM as u64);
        assert_eq!(first["length_after_nm"], 24 * MM as u64, "both detours shorten on the first call (outer_first={outer_first}): {first}");
        assert_eq!(first["corners_after"], 0);
        let remaining = all_tracks(&s);
        assert_eq!(remaining, vec![Uuid::from_u128(0x6100_0000), Uuid::from_u128(0x6200_0000)]);
        assert_clearance_and_short_clean(&mut s);

        let revision = s.revision();
        let second = gloss(&mut s, &remaining, "strong", false);
        assert_eq!(second["changed"], false, "a repeat gloss changes nothing (outer_first={outer_first}): {second}");
        assert_eq!(second["length_before_nm"], first["length_after_nm"]);
        assert_eq!(second["length_after_nm"], first["length_after_nm"]);
        assert_eq!(s.revision(), revision);
        s.apply("edit.undo", &json!({})).unwrap();
        assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), encode_documents(before).unwrap());
    }
}

/// The overlay reuses speculative slots after no-op chains rather than accumulating
/// two hidden sources and two added legs for every already-optimal elbow.
#[test]
fn gloss_releases_overlay_slots_for_thousands_of_unchanged_chains() {
    let mut s = disjoint_elbow_fixture(2049, true);
    let before = s.snapshot().unwrap();
    let selected = all_tracks(&s);
    let revision = s.revision();
    assert_eq!(selected.len(), 4098);
    let report = gloss(&mut s, &selected, "strong", false);
    assert_eq!(report["corners_before"], 2049);
    assert_eq!(report["corners_after"], 2049);
    assert_eq!(report["changed"], false);
    assert_eq!(report["before"], json!([]));
    assert_eq!(report["after"], json!([]));
    assert_eq!(s.revision(), revision);
    assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));
}

/// Each changed elbow uses three slots (two hidden originals and one new leg).
/// A chain exceeding the work budget must not publish any prefix of the transaction.
#[test]
fn gloss_rejects_work_overlay_exhaustion_atomically() {
    let mut s = disjoint_elbow_fixture(2731, false);
    let selected = all_tracks(&s);
    assert_eq!(gloss(&mut s, &selected[..2], "strong", true)["changed"], true);
    let before = s.snapshot().unwrap();
    let revision = s.revision();
    let params = json!({"board":board(&s),"tracks":selected,"strength":"strong","expected_revision":revision});
    let err = s.execute(GLOSS_TRACKS, &params).unwrap_err();
    assert!(matches!(err, CommandError::CapExceeded(message) if message.contains("overlay supports at most 8192")));
    assert_eq!(s.revision(), revision);
    assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));
}

/// Dry run returns the exact same diff without changing revision or history, and an
/// oversized report is refused with `cap_exceeded` before anything changes.
#[test]
fn gloss_dry_run_and_report_budget_are_enforced() {
    let mut s = tests::routed_fixture();
    let front = tests::copper_layers(&s)[0];
    add(&mut s, front, DEFAULT_WIDTH_NM, &[at(0, 10 * MM), at(0, 14 * MM), at(6 * MM, 14 * MM), at(6 * MM, 10 * MM)]);
    let tracks = all_tracks(&s);
    let rev = s.revision();
    let before = encode_documents(s.snapshot().unwrap()).unwrap();

    let preview = gloss(&mut s, &tracks, "strong", true);
    assert_eq!(s.revision(), rev);
    assert_eq!(encode_documents(s.snapshot().unwrap()).unwrap(), before);
    assert_eq!(preview["changed"], true);
    assert_eq!(preview["dry_run"], true);

    // Budget smaller than report refuses before changing anything.
    let size = serde_json::to_vec(&preview).unwrap().len();
    let params = json!({"board": board(&s), "tracks": tracks, "dry_run": false, "expected_revision": s.revision()});
    let err = s.gloss_tracks_within(&params, size.saturating_sub(1)).unwrap_err();
    assert!(matches!(err, CommandError::CapExceeded(_)), "expected CapExceeded, got {err:?}");
    assert_eq!(s.revision(), rev);

    // Applied report matches preview modulo `dry_run`.
    let applied = gloss(&mut s, &tracks, "strong", false);
    let mut expected = preview;
    expected["dry_run"] = json!(false);
    assert_eq!(applied, expected);
}

/// Admission checks only O(1) shape/bounds for `pcb.gloss_tracks`, deferring per-element UUID
/// parsing, uniqueness, board membership, sweep planning and full candidate validation to the
/// resumable copper worker so large selections and live MCP requests do not stall the editor.
#[test]
fn gloss_defers_track_id_validation_and_candidate_preparation_off_editor_thread() {
    let mut s = tests::routed_fixture();
    let front = tests::copper_layers(&s)[0];
    add(&mut s, front, DEFAULT_WIDTH_NM, &[at(0, 10 * MM), at(0, 14 * MM), at(6 * MM, 14 * MM), at(6 * MM, 10 * MM)]);
    let tracks = all_tracks(&s);
    let target = board(&s);
    let revision = s.revision();

    let empty_err =
        s.prepare_copper_edit_owned(GLOSS_TRACKS, json!({"board":target,"tracks":[],"dry_run":true,"expected_revision":revision})).err().unwrap();
    assert!(empty_err.to_string().contains("unique non-nil track UUIDs"), "{empty_err}");
    let too_many: Vec<Value> = vec![json!("00000000-0000-0000-0000-000000000001"); MAX_TRACKS + 1];
    let cap_err = s
        .prepare_copper_edit_owned(GLOSS_TRACKS, json!({"board":target,"tracks":too_many,"dry_run":true,"expected_revision":revision}))
        .err()
        .unwrap();
    assert!(cap_err.to_string().contains("at most 65536 IDs"), "{cap_err}");
    let extra_err =
        s.prepare_copper_edit_owned(GLOSS_TRACKS, json!({"board":target,"tracks":tracks,"bogus":true,"expected_revision":revision})).err().unwrap();
    assert!(extra_err.to_string().contains("no parameter `bogus`"), "{extra_err}");

    let mut deferred_ids: Vec<Value> = (1..=299u128).map(|n| json!(Uuid::from_u128(n))).collect();
    deferred_ids.push(json!("not-a-uuid"));
    let mut bad_job =
        s.prepare_copper_edit_owned(GLOSS_TRACKS, json!({"board":target,"tracks":deferred_ids,"dry_run":true,"expected_revision":revision})).unwrap();
    assert!(!bad_job.step(128), "validation must yield before scanning 300 entries");
    assert!(!bad_job.step(128), "validation must remain bounded across steps");
    while !bad_job.step(128) {}
    let deferred_err = bad_job.take_result().err().unwrap();
    assert!(deferred_err.to_string().contains("unique non-nil track UUIDs"), "{deferred_err}");

    let dup_ids = vec![json!(tracks[0]), json!(tracks[0])];
    let mut dup_job =
        s.prepare_copper_edit_owned(GLOSS_TRACKS, json!({"board":target,"tracks":dup_ids,"dry_run":true,"expected_revision":revision})).unwrap();
    while !dup_job.step(128) {}
    assert!(dup_job.take_result().err().unwrap().to_string().contains("unique non-nil track UUIDs"));

    // Dropping a half-stepped job cancels cleanly without changing snapshot or revision.
    let before = s.snapshot().unwrap();
    let mut canceled = s
        .prepare_copper_edit_owned(
            GLOSS_TRACKS,
            json!({"board":target,"tracks":tracks,"strength":"strong","dry_run":false,"expected_revision":revision}),
        )
        .unwrap();
    assert!(!canceled.step(2));
    drop(canceled);
    assert_eq!(s.revision(), revision);
    assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &before));

    // Apply runs full candidate validation once during worker steps and not on commit.
    let before_worker = crate::pin_functions::FULL_PREPARATIONS.get();
    let mut apply_job = s
        .prepare_copper_edit_owned(
            GLOSS_TRACKS,
            json!({"board":target,"tracks":tracks,"strength":"strong","dry_run":false,"expected_revision":revision}),
        )
        .unwrap();
    assert_eq!(crate::pin_functions::FULL_PREPARATIONS.get(), before_worker);
    while !apply_job.step(64) {}
    let after_worker = crate::pin_functions::FULL_PREPARATIONS.get();
    assert!(after_worker > before_worker, "worker preparation must run full candidate validation during worker steps");
    let prepared = apply_job.take_result().unwrap().unwrap();
    assert!(prepared.is_worker_prepared());
    let (new_rev, report) = s.commit_copper_edit_with_report(prepared).unwrap();
    assert_eq!(crate::pin_functions::FULL_PREPARATIONS.get(), after_worker, "commit must publish without re-running full preparation");
    assert_eq!(new_rev, revision + 1);
    assert_eq!(report.unwrap()["gloss_tracks"]["changed"], json!(true));
    assert_eq!(tests::view(&s).tracks().len(), 1);
}

/// Read-only sessions refuse `pcb.gloss_tracks` on both execute and prepared paths (even on
/// dry run), and boards containing circular arc tracks are refused with `unavailable`.
#[test]
fn gloss_refuses_read_only_session_and_non_linear_copper_without_edits() {
    let mut s = tests::routed_fixture();
    let front = tests::copper_layers(&s)[0];
    add(&mut s, front, DEFAULT_WIDTH_NM, &[at(0, 10 * MM), at(0, 14 * MM), at(6 * MM, 14 * MM), at(6 * MM, 10 * MM)]);
    let tracks = all_tracks(&s);

    let mut ro = Session::with_scope(crate::SessionScope::ReadOnly);
    ro.open_snapshot(s.snapshot().unwrap());
    let ro_before = ro.snapshot().unwrap();
    let ro_rev = ro.revision();
    for dry_run in [true, false] {
        let params = json!({"board": board(&ro), "tracks": tracks, "dry_run": dry_run, "expected_revision": ro_rev});
        assert!(matches!(ro.execute(GLOSS_TRACKS, &params), Err(CommandError::OutOfScope { .. })));
        assert!(matches!(ro.prepare_copper_edit(GLOSS_TRACKS, &params), Err(CommandError::OutOfScope { .. })));
        assert_eq!(ro.revision(), ro_rev);
        assert!(std::sync::Arc::ptr_eq(&ro.snapshot().unwrap(), &ro_before));
    }

    s.execute(
        crate::board::arc::SET_ARCS,
        &json!({
            "board": board(&s),
            "expected_revision": s.revision(),
            "arcs": [{
                "id": "00000000-0000-0000-0000-000000000001",
                "layer": front,
                "width_nm": DEFAULT_WIDTH_NM,
                "center": at(20 * MM, 20 * MM),
                "start": at(25 * MM, 20 * MM),
                "end": at(20 * MM, 25 * MM),
                "direction": "clockwise"
            }]
        }),
    )
    .unwrap();
    let arc_before = s.snapshot().unwrap();
    let arc_rev = s.revision();
    for strength in ["off", "strong"] {
        let params = json!({"board": board(&s), "tracks": tracks, "strength": strength, "expected_revision": arc_rev});
        assert!(matches!(s.execute(GLOSS_TRACKS, &params), Err(CommandError::Unavailable(_))));
        assert_eq!(s.revision(), arc_rev);
        assert!(std::sync::Arc::ptr_eq(&s.snapshot().unwrap(), &arc_before));
    }
}

/// Build `elbow_count` spaced 90° elbows (2 tracks each) on a 100-column grid within bounded
/// board coordinates so large-scale gloss regressions stay well within clearance and overlay caps.
fn grid_elbow_fixture(elbow_count: i64) -> Session {
    let mut s = tests::routed_fixture();
    let front = tests::copper_layers(&s)[0];
    let mut project = s.project().unwrap().clone();
    let b = std::sync::Arc::make_mut(&mut project.board);
    for n in 0..elbow_count {
        let x = (-200 + (n % 100) * 4) * MM;
        let y = (60 + (n / 100) * 4) * MM;
        let points = [at(x, y), at(x, y + MM), at(x + MM, y + MM)];
        for (i, leg) in points.windows(2).enumerate() {
            b.tracks.push(Track {
                id: Uuid::from_u128(0x7400_0000 + n as u128 * 2 + i as u128),
                layer: front,
                width_nm: DEFAULT_WIDTH_NM,
                start: leg[0],
                end: leg[1],
                locked: false,
            });
        }
    }
    s.open_snapshot(std::sync::Arc::new(project));
    s
}

/// Scale regression: glossing 100/1,000 tracks and 1,000/10,000 tracks uses the per-layer X
/// obstacle index rather than scanning every board object per chain.
#[test]
fn gloss_homotopy_index_avoids_board_scan_at_scale() {
    for (elbows, selected_elbows, max_visits) in [(500i64, 50usize, 2_000usize), (5_000i64, 500usize, 100_000usize)] {
        let mut s = grid_elbow_fixture(elbows);
        let all = all_tracks(&s);
        assert_eq!(all.len(), (elbows * 2) as usize);
        let selected = all[..selected_elbows * 2].to_vec();
        let _ = gloss::take_homotopy_visits();
        let start = std::time::Instant::now();
        let report = gloss(&mut s, &selected, "strong", false);
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let visits = gloss::take_homotopy_visits();
        eprintln!(
            "gloss scale: total_tracks={} selected_tracks={} changed={} visits={} elapsed_ms={:.2}",
            elbows * 2,
            selected.len(),
            report["changed"],
            visits,
            elapsed_ms
        );
        assert_eq!(report["changed"], true);
        assert_eq!(report["removed"].as_array().unwrap().len(), selected_elbows);
        assert_eq!(report["reshaped"].as_array().unwrap().len(), selected_elbows);
        assert_eq!(tests::view(&s).tracks().len(), (elbows * 2) as usize - selected_elbows);
        assert!(
            visits <= max_visits,
            "homotopy check scanned too many obstacles ({visits} > {max_visits}) for {} tracks / {} selected",
            elbows * 2,
            selected.len()
        );
        let surviving: Vec<_> = selected.iter().step_by(2).copied().collect();
        assert_eq!(gloss(&mut s, &surviving, "strong", false)["changed"], false);
    }
}
