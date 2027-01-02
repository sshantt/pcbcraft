//! Spreading parallel tracks through the shared command, on boards built with production commands.
use super::*;
use crate::{
    board::{
        drc::{CHECK_DESIGN, tests::outline_square},
        matching_groups::{CREATE, report::REPORT},
        power::tests::command::drop_command::net_pads,
        track::{
            pair_route::tests::{MM, p, routed_with_spare_net},
            tests::{copper_layers, routed_fixture, view},
        },
        zones::{ADD_ZONE, Connection, Options},
    },
    persistence::encode_documents,
};

const WIDTH_NM: i64 = 200_000;
/// The board's clearance, and the gap the tracks start with.
const MIN_GAP_NM: i64 = 150_000;
const TARGET_NM: i64 = 300_000;
const PITCH_NM: i64 = WIDTH_NM + MIN_GAP_NM;

/// Run one command at the current revision.
fn run(s: &mut Session, command: &str, mut params: Value) -> Value {
    params["expected_revision"] = json!(s.revision());
    s.execute(command, &params).unwrap_or_else(|error| panic!("{command}: {error}"))
}

/// Preview `scope` (`tracks` or `target`) at the target gap and return the report.
fn preview(s: &mut Session, mut scope: Value) -> Value {
    scope["dry_run"] = json!(true);
    scope["gap_nm"] = json!(TARGET_NM);
    run(s, SPREAD_TRACKS, scope)["spread_tracks"].clone()
}

/// Apply `selection` of the same request with its `plan_token`, or return the refusal.
fn spread(s: &mut Session, mut scope: Value, selection: &Value, plan_token: &Value) -> Result<Value, String> {
    scope["selection"] = selection.clone();
    scope["plan_token"] = plan_token.clone();
    scope["gap_nm"] = json!(TARGET_NM);
    scope["expected_revision"] = json!(s.revision());
    s.execute(SPREAD_TRACKS, &scope).map(|reply| reply["spread_tracks"].clone()).map_err(|error| error.to_string())
}

/// How many findings of each kind the design check reports.
fn findings(s: &mut Session) -> Value {
    s.execute(CHECK_DESIGN, &json!({})).unwrap()["design_check"]["counts"].clone()
}

fn saved(s: &Session) -> crate::persistence::Documents {
    encode_documents(s.snapshot().unwrap()).unwrap()
}

/// Draw one 0.2 mm track without a net on the top copper layer.
fn draw(s: &mut Session, a: Point, b: Point) -> Uuid {
    let layer = copper_layers(s)[0];
    run(s, ADD_TRACKS, json!({"layer":layer,"width_nm":WIDTH_NM,"points":[a, b]}));
    between(s, a, b)
}

fn between(s: &Session, a: Point, b: Point) -> Uuid {
    view(s).tracks().iter().find(|track| [track.start, track.end] == [a, b] || [track.end, track.start] == [a, b]).unwrap().id
}

fn ends(s: &Session, id: Uuid) -> [Point; 2] {
    view(s).tracks().iter().find(|track| track.id == id).map(|track| [track.start, track.end]).unwrap()
}

/// The report's row for the gap between two tracks.
fn gap(report: &Value, a: Uuid, b: Uuid) -> Value {
    let rows = report["gaps"].as_array().unwrap();
    rows.iter().find(|row| row["tracks"] == json!([a, b]) || row["tracks"] == json!([b, a])).unwrap_or_else(|| panic!("{report:#}")).clone()
}

fn set_clearance(s: &mut Session) {
    let board = view(s).target.board;
    let rules = crate::board::rules::Values { clearance_nm: MIN_GAP_NM, edge_clearance_nm: 200_000, ..Default::default() };
    run(s, crate::SET_RULES, json!({"board":board,"rules":rules}));
}

fn lock(s: &mut Session, track: Uuid) {
    let board = view(s).target.board;
    run(s, SET_COPPER_LOCKED, json!({"board":board,"tracks":[track],"locked":true}));
}

/// Where the first of the three tracks lies; the others follow at larger y.
const TOP_NM: i64 = 40 * MM + PITCH_NM;

/// Three parallel 10 mm tracks, 0.15 mm apart, on a board with a 0.15 mm clearance.
fn three_tracks() -> (Session, [Uuid; 3]) {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let tracks = [0, 1, 2].map(|row| draw(&mut s, p(40 * MM, TOP_NM + row * PITCH_NM), p(50 * MM, TOP_NM + row * PITCH_NM)));
    (s, tracks)
}

/// The y of each horizontal track, relative to where [`three_tracks`] drew it.
fn moved(s: &Session, tracks: [Uuid; 3]) -> [i64; 3] {
    let mut row = 0;
    tracks.map(|track| {
        let [start, end] = ends(s, track);
        assert_eq!((start.x_nm, end.x_nm, start.y_nm), (40 * MM, 50 * MM, end.y_nm));
        row += 1;
        start.y_nm - TOP_NM - (row - 1) * PITCH_NM
    })
}

/// With room on both sides, both gaps go from 0.15 mm to 0.30 mm in one undo step. The design
/// check finds nothing new, a repeat changes nothing, and Undo restores the saved board exactly.
#[test]
fn three_tracks_reach_the_target() {
    let (mut s, tracks) = three_tracks();
    let (before, revision, checked) = (saved(&s), s.revision(), findings(&mut s));
    let scope = json!({"tracks":tracks});

    let report = preview(&mut s, scope.clone());
    assert_eq!((s.revision(), saved(&s) == before), (revision, true), "a preview edits nothing");
    assert_eq!(report["gaps"].as_array().unwrap().len(), 2, "{report:#}");
    for pair in [[0, 1], [1, 2]] {
        let row = gap(&report, tracks[pair[0]], tracks[pair[1]]);
        assert_eq!((&row["old_gap_nm"], &row["proposed_gap_nm"]), (&json!(MIN_GAP_NM), &json!(TARGET_NM)), "{row}");
        assert_eq!((&row["reached_target"], &row["limit"]), (&json!(true), &Value::Null), "{row}");
    }
    assert_eq!(report["spread"].as_array().unwrap().len(), 2, "the middle track stays: {report:#}");
    assert_eq!(report["retained"], json!([tracks[1]]));

    let applied = spread(&mut s, scope.clone(), &report["spread"], &report["plan_token"]).unwrap();
    assert_eq!(applied["changes"], report["changes"], "the edit is the one previewed");
    assert_eq!(s.revision(), revision + 1);
    assert_eq!(moved(&s, tracks), [-MIN_GAP_NM, 0, MIN_GAP_NM]);
    assert_eq!(findings(&mut s), checked);

    let after = saved(&s);
    let again = preview(&mut s, scope.clone());
    assert_eq!((&again["changed"], &again["spread"], &again["gaps"]), (&json!(false), &json!([]), &json!([])), "{again:#}");
    assert_eq!(spread(&mut s, scope, &report["spread"], &again["plan_token"]).unwrap()["changed"], false);
    assert_eq!((s.revision(), saved(&s) == after), (revision + 1, true), "a repeat publishes nothing");

    s.apply("edit.undo", &json!({})).unwrap();
    assert!(saved(&s) == before);
}

/// Copper across the way on both sides leaves both gaps as they are and is named as the reason.
/// Parallel tracks outside the request do the same, because they may not be pushed.
#[test]
fn an_obstruction_leaves_the_gaps_unchanged() {
    let (mut s, tracks) = three_tracks();
    let bottom = TOP_NM + 2 * PITCH_NM;
    let above = draw(&mut s, p(45 * MM, TOP_NM - 3 * MM), p(45 * MM, TOP_NM - PITCH_NM));
    let below = draw(&mut s, p(45 * MM, bottom + PITCH_NM), p(45 * MM, bottom + 3 * MM));
    let report = preview(&mut s, json!({"tracks":tracks}));
    assert_eq!((&report["changed"], &report["changes"]), (&json!(false), &json!([])), "{report:#}");
    assert_eq!(report["gaps"].as_array().unwrap().len(), 2, "{report:#}");
    for pair in [[0, 1], [1, 2]] {
        let row = gap(&report, tracks[pair[0]], tracks[pair[1]]);
        assert_eq!((&row["old_gap_nm"], &row["proposed_gap_nm"]), (&json!(MIN_GAP_NM), &json!(MIN_GAP_NM)), "{row}");
        assert_eq!(row["limit"]["kind"], "clearance", "{row}");
        assert!([json!(above), json!(below)].contains(&row["limit"]["object"]), "{row}");
        assert_eq!(row["limit"]["required_nm"], MIN_GAP_NM, "{row}");
    }

    let (mut s, tracks) = three_tracks();
    let guards = [TOP_NM - PITCH_NM, bottom + PITCH_NM].map(|y| draw(&mut s, p(40 * MM, y), p(50 * MM, y)));
    let report = preview(&mut s, json!({"tracks":tracks}));
    assert_eq!(report["changed"], false, "{report:#}");
    let rows = report["gaps"].as_array().unwrap();
    assert_eq!(rows.len(), 4, "the two gaps to the guards are listed too: {report:#}");
    for row in rows {
        assert_eq!((&row["proposed_gap_nm"], &row["limit"]["kind"]), (&json!(MIN_GAP_NM), &json!("fixed_track")), "{row}");
        assert_eq!(row["limit"]["reason"], "not_addressed", "{row}");
        assert!([json!(guards[0]), json!(guards[1])].contains(&row["limit"]["track"]), "{row}");
    }
}

/// A locked track stays and is reported; the other two move away from it to the target.
#[test]
fn a_locked_track_stays() {
    let (mut s, tracks) = three_tracks();
    lock(&mut s, tracks[0]);
    let scope = json!({"tracks":tracks});
    let report = preview(&mut s, scope.clone());
    assert_eq!(report["skipped"], json!([{"reason":"locked","tracks":[tracks[0]]}]), "{report:#}");
    spread(&mut s, scope.clone(), &report["spread"], &report["plan_token"]).unwrap();
    assert_eq!(moved(&s, tracks), [0, MIN_GAP_NM, 2 * MIN_GAP_NM]);
}

/// The board edge blocks one side, so the tracks move to the other. Leaving out the track that
/// was pushed ahead would put copper too close, and the whole edit is refused.
#[test]
fn an_unsafe_selection_is_refused() {
    let (mut s, tracks) = three_tracks();
    outline_square(&mut s, 30, 40, 40);
    let scope = json!({"tracks":tracks});
    let report = preview(&mut s, scope.clone());
    assert_eq!(report["spread"].as_array().unwrap().len(), 2, "{report:#}");
    let (before, revision) = (saved(&s), s.revision());
    let refusal = spread(&mut s, scope.clone(), &json!([tracks[1]]), &report["plan_token"]).unwrap_err();
    assert!(refusal.contains("not safe together") && refusal.contains("clearance"), "{refusal}");
    let refusal = spread(&mut s, scope.clone(), &json!([tracks[0]]), &report["plan_token"]).unwrap_err();
    assert!(refusal.contains("do not move in this preview"), "{refusal}");
    assert_eq!((s.revision(), saved(&s) == before), (revision, true), "a refused edit changes nothing");

    spread(&mut s, scope, &report["spread"], &report["plan_token"]).unwrap();
    assert_eq!(moved(&s, tracks), [0, MIN_GAP_NM, 2 * MIN_GAP_NM]);
}

/// Leaving a track out keeps it in place and moves the others exactly as previewed. An apply
/// needs a selection, a matching `plan_token` and the preview's revision.
#[test]
fn a_selection_moves_only_its_tracks() {
    let (mut s, tracks) = three_tracks();
    let scope = json!({"tracks":tracks});
    let report = preview(&mut s, scope.clone());
    let reviewed = s.revision();
    let missing = s.execute(SPREAD_TRACKS, &json!({"tracks":tracks,"gap_nm":TARGET_NM,"expected_revision":reviewed})).unwrap_err();
    assert!(missing.to_string().contains("selection"), "{missing}");

    let initial = saved(&s);
    let applied = spread(&mut s, scope.clone(), &json!([tracks[2]]), &report["plan_token"]).unwrap();
    assert_eq!(moved(&s, tracks), [0, 0, MIN_GAP_NM]);
    assert_eq!((&applied["spread"], &applied["selected"]), (&report["spread"], &json!([tracks[2]])));
    let row = gap(&applied, tracks[0], tracks[1]);
    assert_eq!((&row["proposed_gap_nm"], &row["limit"]["kind"]), (&json!(MIN_GAP_NM), &json!("not_selected")), "{row}");

    let before = saved(&s);
    let stale =
        json!({"tracks":tracks,"selection":report["spread"],"plan_token":report["plan_token"],"gap_nm":TARGET_NM,"expected_revision":reviewed});
    let error = s.execute(SPREAD_TRACKS, &stale).unwrap_err();
    assert!(matches!(error, CommandError::StaleRevision { .. }), "{error}");
    assert_eq!((s.revision(), saved(&s) == before), (reviewed + 1, true), "a stale apply changes nothing");

    // Repeating the same three-track scope and same selection `[tracks[2]]` at the resulting
    // revision with a fresh preview token must be a no-op (must not commit an orphan push to
    // 0.375 mm while the unselected 0.15 mm gap stays unchanged).
    let repeat_preview =
        run(&mut s, SPREAD_TRACKS, json!({"tracks":tracks,"selection":[tracks[2]],"gap_nm":TARGET_NM,"dry_run":true}))["spread_tracks"].clone();
    assert_eq!(
        (&repeat_preview["changed"], &repeat_preview["changes"], &repeat_preview["selected"]),
        (&json!(false), &json!([]), &json!([])),
        "{repeat_preview:#}"
    );
    let repeat_applied = spread(&mut s, scope.clone(), &json!([tracks[2]]), &repeat_preview["plan_token"]).unwrap();
    assert_eq!((&repeat_applied["changed"], &repeat_applied["changes"]), (&json!(false), &json!([])), "{repeat_applied:#}");
    assert_eq!(moved(&s, tracks), [0, 0, MIN_GAP_NM]);
    assert_eq!((s.revision(), saved(&s) == before), (reviewed + 1, true), "repeating a completed selection publishes nothing");

    // Using the fresh full preview token with the same completed selection is also a no-op.
    let fresh_full = preview(&mut s, scope.clone());
    let repeat_full_token = spread(&mut s, scope, &json!([tracks[2]]), &fresh_full["plan_token"]).unwrap();
    assert_eq!((&repeat_full_token["changed"], &repeat_full_token["changes"]), (&json!(false), &json!([])), "{repeat_full_token:#}");
    assert_eq!((s.revision(), saved(&s) == before), (reviewed + 1, true));

    // Undo history still restores the pre-spread board in one step.
    s.apply("edit.undo", &json!({})).unwrap();
    assert!(saved(&s) == initial);
}

/// A routed run between two pads moves with its corners: its legs change length on their own
/// lines, the pads keep their tracks, and no connection opens. A track straight from a pad stays.
#[test]
fn a_routed_run_keeps_its_connections() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let (_, pads, target) = net_pads(&s);
    let (a, b) = (pads[0].2, pads[2].2);
    let y = a.y_nm.max(b.y_nm) + 4 * MM;
    let corners = [p(a.x_nm, y), p(b.x_nm, y)];
    let layer = copper_layers(&s)[0];
    run(&mut s, ADD_TRACKS, json!({"layer":layer,"width_nm":WIDTH_NM,"points":[a, corners[0], corners[1], b]}));
    let (legs, routed) = ([between(&s, a, corners[0]), between(&s, corners[1], b)], between(&s, corners[0], corners[1]));
    let beside = draw(&mut s, p(a.x_nm + MM, y + PITCH_NM), p(a.x_nm + 6 * MM, y + PITCH_NM));
    let checked = findings(&mut s);

    let own = preview(&mut s, json!({"target":target}));
    let held = own["skipped"].as_array().unwrap().iter().find(|row| row["reason"] == "component_connection").unwrap().clone();
    assert!(legs.iter().all(|leg| held["tracks"].as_array().unwrap().contains(&json!(leg))), "{own:#}");

    let scope = json!({"tracks":[routed, beside]});
    let report = preview(&mut s, scope.clone());
    let change = |id: Uuid| report["changes"].as_array().unwrap().iter().find(|row| row["track"] == json!(id)).unwrap()["change"].clone();
    assert_eq!([routed, beside, legs[0], legs[1]].map(change), ["moved", "moved", "reshaped", "reshaped"].map(|change| json!(change)));
    spread(&mut s, scope.clone(), &report["spread"], &report["plan_token"]).unwrap();
    let up = y - MIN_GAP_NM / 2;
    assert_eq!(between(&s, p(a.x_nm, up), p(b.x_nm, up)), routed);
    assert_eq!([between(&s, a, p(a.x_nm, up)), between(&s, p(b.x_nm, up), b)], legs);
    assert_eq!(ends(&s, beside)[0].y_nm, y + PITCH_NM + MIN_GAP_NM / 2);
    assert_eq!(findings(&mut s), checked, "no connection opened and nothing new was found");
    assert_eq!(preview(&mut s, scope)["changed"], false);
}

/// A differential pair and a length-matched net keep their tracks, gap, lengths and skew, while
/// the single tracks beside them move away.
#[test]
fn constrained_nets_stay_as_routed() {
    let (mut f, coupled, net) = routed_with_spare_net();
    set_clearance(&mut f.s);
    let members = json!([{"kind":"net","net":net},{"kind":"pair","pair":f.pair}]);
    let group = json!({"name":"Lanes","members":members,"tolerance":{"kind":"absolute","length_nm":100_000},"max_pair_skew_nm":MM});
    let group = run(&mut f.s, CREATE, group)["matching_group"]["id"].clone();
    let lengths = |s: &mut Session| s.execute(REPORT, &json!({"group":group})).unwrap()["matching_group_report"]["groups"][0].clone();
    let matched = view(&f.s).tracks().iter().find(|t| (t.start.x_nm, t.end.x_nm) == (3 * MM, 3 * MM)).unwrap().id;
    let routed: Vec<Track> = view(&f.s).tracks().to_vec();
    let y = 6_200_000 + PITCH_NM;
    let by_pair = draw(&mut f.s, p(9 * MM, y), p(21 * MM, y));
    let by_matched = draw(&mut f.s, p(3 * MM - PITCH_NM, 7 * MM), p(3 * MM - PITCH_NM, 13 * MM));
    let (measured, checked) = (lengths(&mut f.s), findings(&mut f.s));

    let report = preview(&mut f.s, json!({}));
    let mut spread_ids = [by_pair, by_matched];
    spread_ids.sort();
    assert_eq!(report["spread"], json!(spread_ids), "{report:#}");
    let skipped = |reason: &str| report["skipped"].as_array().unwrap().iter().find(|row| row["reason"] == reason).unwrap()["tracks"].clone();
    assert!(coupled.iter().all(|id| skipped("differential_pair").as_array().unwrap().contains(&json!(id))), "{report:#}");
    assert!(skipped("length_matched").as_array().unwrap().contains(&json!(matched)), "{report:#}");
    let own = gap(&report, coupled[0], coupled[1]);
    assert_eq!((&own["old_gap_nm"], &own["proposed_gap_nm"]), (&json!(200_000), &json!(200_000)), "{own}");
    assert_eq!(own["limit"]["reason"], "differential_pair", "{own}");

    let applied = spread(&mut f.s, json!({}), &report["spread"], &report["plan_token"]).unwrap();
    assert_eq!(gap(&applied, coupled[1], by_pair)["proposed_gap_nm"], TARGET_NM);
    assert_eq!(gap(&applied, matched, by_matched)["proposed_gap_nm"], TARGET_NM);
    assert!(routed.iter().all(|track| view(&f.s).tracks().contains(track)), "constrained copper is untouched");
    assert_eq!(lengths(&mut f.s), measured, "lengths and skew are unchanged");
    assert_eq!(findings(&mut f.s), checked);
}

/// Diagonal tracks stay on whole nanometres and at 45 degrees, and a repeat finds nothing to do.
#[test]
fn diagonal_tracks_reach_the_target() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    // 247,488 nm along both axes is 350,000.9 nm across.
    let offset = 247_488;
    let a = draw(&mut s, p(40 * MM, 40 * MM), p(50 * MM, 50 * MM));
    let b = draw(&mut s, p(40 * MM + offset, 40 * MM - offset), p(50 * MM + offset, 50 * MM - offset));
    let scope = json!({"tracks":[a, b]});
    let report = preview(&mut s, scope.clone());
    spread(&mut s, scope.clone(), &report["spread"], &report["plan_token"]).unwrap();
    for id in [a, b] {
        let [start, end] = ends(&s, id);
        assert_eq!((end.x_nm - start.x_nm, end.y_nm - start.y_nm), (10 * MM, 10 * MM));
    }
    let row = gap(&report, a, b);
    let proposed = row["proposed_gap_nm"].as_i64().unwrap();
    assert!((TARGET_NM..=TARGET_NM + 2).contains(&proposed), "{row}");
    assert_eq!(preview(&mut s, scope)["gaps"], json!([]));
}

/// Moving the upper track would pinch off the neck through which a zone joins two vias, so both
/// tracks beside the zone stay and the report says why.
#[test]
fn a_zone_keeps_what_it_joins() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let (_, _, target) = net_pads(&s);
    let layer = copper_layers(&s)[0];
    draw(&mut s, p(50 * MM, 39 * MM), p(50 * MM, 43 * MM));
    let y = 43_850_000;
    let tracks = [y, y + PITCH_NM].map(|y| draw(&mut s, p(47 * MM, y), p(53 * MM, y)));
    for x in [42 * MM, 58 * MM] {
        run(&mut s, ADD_VIA, json!({"at":p(x, 42 * MM),"target":target,"via_diameter_nm":600_000,"via_drill_nm":300_000}));
    }
    let outline = [p(40 * MM, 40 * MM), p(60 * MM, 40 * MM), p(60 * MM, 44 * MM), p(40 * MM, 44 * MM)];
    let options = Options { connection: Connection::Solid, min_width_nm: 250_000, ..Options::default() };
    run(&mut s, ADD_ZONE, json!({"layer":layer,"target":target,"points":outline,"options":options}));
    // The neck is 0.35 mm wide; half of the missing distance would leave 0.20 mm of it.
    let params = json!({"tracks":tracks,"gap_nm":450_000,"dry_run":true});
    let report = run(&mut s, SPREAD_TRACKS, params)["spread_tracks"].clone();
    assert_eq!(report["changed"], false, "{report:#}");
    assert_eq!(gap(&report, tracks[0], tracks[1])["limit"]["kind"], "zone_connectivity", "{report:#}");
}

/// A change that adds a design check finding is taken back. The routing query knows no
/// hole-to-copper rule, so moving the top track toward the via passes it and fails the check.
#[test]
fn a_new_design_check_finding_is_taken_back() {
    let (mut s, tracks) = three_tracks();
    let (_, _, target) = net_pads(&s);
    let via = p(45 * MM, TOP_NM - 750_000);
    run(&mut s, ADD_VIA, json!({"at":via,"target":target,"via_diameter_nm":600_000,"via_drill_nm":300_000}));
    let scope = json!({"tracks":tracks});
    let free = preview(&mut s, scope.clone());
    let place = |report: &Value| report["changes"].as_array().unwrap().iter().any(|row| row["track"] == json!(tracks[0]));
    assert!(place(&free), "the copper rule alone lets the top track move: {free:#}");

    let board = view(&s).target.board;
    let rules = view(&s).effective_rules().values;
    run(&mut s, crate::SET_RULES, json!({"board":board,"rules":rules,"hole_spacing":{"hole_to_copper_nm":400_000}}));
    let checked = findings(&mut s);
    let report = preview(&mut s, scope.clone());
    assert!(!place(&report), "{report:#}");
    spread(&mut s, scope, &report["spread"], &report["plan_token"]).unwrap();
    assert_eq!(moved(&s, tracks), [0, MIN_GAP_NM, 2 * MIN_GAP_NM]);
    assert_eq!(findings(&mut s), checked);
}

/// A footprint rule area forbidding tracks blocks spreading into it and is named in `limit`.
#[test]
fn a_rule_area_blocks_spreading() {
    use crate::board::{definition, footprint_rule_area::RuleArea, padstack::CopperSelector};
    let (mut s, tracks) = three_tracks();
    let origin = view(&s).footprints().next().unwrap().position;
    let mut project = (*s.snapshot().unwrap()).clone();
    // Place a "Fence" rule area just above tracks[0] so moving it upward enters the area,
    // and another just below tracks[2] so moving downward is blocked too.
    let bottom = TOP_NM + 2 * PITCH_NM;
    let rect = |y0: i64, y1: i64| {
        [(42 * MM, y0), (48 * MM, y0), (48 * MM, y1), (42 * MM, y1)]
            .map(|(x_nm, y_nm)| Point { x_nm: x_nm - origin.x_nm, y_nm: y_nm - origin.y_nm })
            .to_vec()
    };
    for definition in Arc::make_mut(&mut project.board).definitions.values_mut() {
        let definition = Arc::make_mut(definition);
        definition.format = definition::CURRENT_FORMAT.into();
        definition.rule_areas = vec![
            RuleArea {
                id: "fence-top".into(),
                name: Some("Fence Top".into()),
                boundary: rect(TOP_NM - 300_000, TOP_NM - 120_000),
                holes: Vec::new(),
                layers: vec![CopperSelector::Mounting],
                disallow: vec![Restriction::Tracks],
                allow_pad_nets: Vec::new(),
            },
            RuleArea {
                id: "fence-bottom".into(),
                name: Some("Fence Bottom".into()),
                boundary: rect(bottom + 120_000, bottom + 300_000),
                holes: Vec::new(),
                layers: vec![CopperSelector::Mounting],
                disallow: vec![Restriction::Tracks],
                allow_pad_nets: Vec::new(),
            },
        ];
    }
    s.open_snapshot(Arc::new(project));
    let report = preview(&mut s, json!({"tracks":tracks}));
    assert_eq!(report["changed"], false, "{report:#}");
    let row = gap(&report, tracks[0], tracks[1]);
    assert_eq!(row["limit"]["kind"], "rule_area", "{row}");
    assert!(row["limit"]["area"].as_str().is_some_and(|area| area.contains("Fence")), "{row}");
}

/// Leaving out a moving track that shares a corner with a selected track is refused cleanly.
#[test]
fn leaving_out_a_shared_corner_track_is_refused() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let layer = copper_layers(&s)[0];
    let corner = p(45 * MM, 45 * MM);
    run(&mut s, ADD_TRACKS, json!({"layer":layer,"width_nm":WIDTH_NM,"points":[p(35 * MM, 45 * MM), corner, p(45 * MM, 55 * MM)]}));
    let horiz = between(&s, p(35 * MM, 45 * MM), corner);
    let vert = between(&s, corner, p(45 * MM, 55 * MM));
    let beside_h = draw(&mut s, p(35 * MM, 45 * MM + PITCH_NM), p(43 * MM, 45 * MM + PITCH_NM));
    let beside_v = draw(&mut s, p(45 * MM - PITCH_NM, 47 * MM), p(45 * MM - PITCH_NM, 55 * MM));
    let scope = json!({"tracks":[horiz, vert, beside_h, beside_v]});
    let report = preview(&mut s, scope.clone());
    let spread_ids: Vec<Uuid> = serde_json::from_value(report["spread"].clone()).unwrap();
    assert!(spread_ids.contains(&horiz) && spread_ids.contains(&vert), "{report:#}");
    let without_vert: Vec<Uuid> = spread_ids.into_iter().filter(|&id| id != vert).collect();
    let (before, revision) = (saved(&s), s.revision());
    let refusal = spread(&mut s, scope, &json!(without_vert), &report["plan_token"]).unwrap_err();
    assert!(refusal.contains("shares a corner"), "{refusal}");
    assert_eq!((s.revision(), saved(&s) == before), (revision, true));
}

/// A large target gap cannot jump a track over an obstacle sitting between its old and new positions.
#[test]
fn a_track_does_not_jump_over_an_obstacle() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let a = draw(&mut s, p(40 * MM, TOP_NM), p(50 * MM, TOP_NM));
    let b = draw(&mut s, p(40 * MM, TOP_NM + PITCH_NM), p(50 * MM, TOP_NM + PITCH_NM));
    // Place two small vias 1 mm above `a` and 1 mm below `b`; a 3 mm target gap would move each
    // track 1.425 mm, landing past the vias unless the swept path is checked.
    let (_, _, target) = net_pads(&s);
    run(&mut s, ADD_VIA, json!({"at":p(45 * MM, TOP_NM - MM),"target":target,"via_diameter_nm":400_000,"via_drill_nm":200_000}));
    run(&mut s, ADD_VIA, json!({"at":p(45 * MM, TOP_NM + PITCH_NM + MM),"target":target,"via_diameter_nm":400_000,"via_drill_nm":200_000}));
    let report = run(&mut s, SPREAD_TRACKS, json!({"tracks":[a, b],"gap_nm":3 * MM,"dry_run":true}))["spread_tracks"].clone();
    assert_eq!(report["changed"], false, "{report:#}");
    let row = gap(&report, a, b);
    assert_eq!(row["limit"]["kind"], "clearance", "{row}");
}

/// A target gap that would push a track past coordinate limits reports `no_corner_room` instead of failing.
#[test]
fn a_large_target_gap_stays_bounded() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let edge = crate::schematic::MAX_CENTER_NM - 500_000;
    let a = draw(&mut s, p(0, edge - PITCH_NM), p(10 * MM, edge - PITCH_NM));
    let b = draw(&mut s, p(0, edge), p(10 * MM, edge));
    lock(&mut s, a);
    let report = run(&mut s, SPREAD_TRACKS, json!({"tracks":[a, b],"gap_nm":2 * MM,"dry_run":true}))["spread_tracks"].clone();
    assert_eq!(report["changed"], false, "{report:#}");
    let row = gap(&report, a, b);
    assert_eq!(row["limit"]["kind"], "no_corner_room", "{row}");
}

/// A read-only preview and a refused apply check detached snapshots so they never evict or
/// invalidate the live session's ready copper zone fill cache.
#[test]
fn preview_and_refused_apply_keep_live_zone_fill_intact() {
    let (mut s, tracks) = three_tracks();
    outline_square(&mut s, -5, -5, 80);
    let (_, _, target) = net_pads(&s);
    let layer = copper_layers(&s)[0];
    run(&mut s, ADD_VIA, json!({"at":p(58 * MM, 42 * MM),"target":target,"via_diameter_nm":600_000,"via_drill_nm":300_000}));
    let outline = [p(38 * MM, 38 * MM), p(60 * MM, 38 * MM), p(60 * MM, 44 * MM), p(38 * MM, 44 * MM)];
    let options = Options { connection: Connection::Solid, min_width_nm: 250_000, ..Options::default() };
    run(&mut s, ADD_ZONE, json!({"layer":layer,"target":target,"points":outline,"options":options}));
    let board_target = view(&s).target;
    let filled = s.execute(crate::REFILL_ZONES, &json!({"board":board_target.board})).unwrap();
    assert_eq!(filled["zone_fill"]["result"]["state"], "ready", "{filled:#}");
    let (generation, ready_fill) = view(&s).completed_zone_fill().unwrap();
    let cached_fill = view(&s).filled_zones().unwrap().unwrap();
    assert!(Arc::ptr_eq(&ready_fill, &cached_fill));

    let scope = json!({"tracks":tracks});
    let report = preview(&mut s, scope.clone());
    assert_eq!(report["changed"], true, "{report:#}");
    assert_eq!(s.zone_fill_status(board_target).unwrap()["zone_fill"]["result"]["state"], "ready");
    let (after_preview_gen, after_preview_fill) = view(&s).completed_zone_fill().unwrap();
    assert_eq!(after_preview_gen, generation);
    assert!(Arc::ptr_eq(&ready_fill, &after_preview_fill));
    assert!(Arc::ptr_eq(&cached_fill, &view(&s).filled_zones().unwrap().unwrap()));

    // Refused apply (middle track does not move in this preview) runs `board_limit` on the
    // whole plan before refusing, and must still leave the live fill slot untouched.
    let refusal = spread(&mut s, scope, &json!([tracks[1]]), &report["plan_token"]).unwrap_err();
    assert!(refusal.contains("do not move in this preview"), "{refusal}");
    assert_eq!(s.zone_fill_status(board_target).unwrap()["zone_fill"]["result"]["state"], "ready");
    let (after_refusal_gen, after_refusal_fill) = view(&s).completed_zone_fill().unwrap();
    assert_eq!(after_refusal_gen, generation);
    assert!(Arc::ptr_eq(&ready_fill, &after_refusal_fill));
    assert!(Arc::ptr_eq(&cached_fill, &view(&s).filled_zones().unwrap().unwrap()));
}

/// Resolving one pre-existing finding of a kind while creating a brand-new finding of the same
/// kind keeps the per-kind count flat, yet must still be caught and taken back.
#[test]
fn net_zero_design_check_replacement_is_taken_back() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let (_, _, target) = net_pads(&s);
    // `a` extends past `b` so `via_old` below `a` starts within the hole-to-copper rule of `a`
    // without touching `b`, while `via_new` above `a` enters the rule once `a` moves up 0.15 mm.
    let a = draw(&mut s, p(40 * MM, TOP_NM), p(55 * MM, TOP_NM));
    let b = draw(&mut s, p(40 * MM, TOP_NM + PITCH_NM), p(46 * MM, TOP_NM + PITCH_NM));
    lock(&mut s, b);
    run(&mut s, ADD_VIA, json!({"at":p(52 * MM, TOP_NM + 600_000),"target":target,"via_diameter_nm":600_000,"via_drill_nm":300_000}));
    run(&mut s, ADD_VIA, json!({"at":p(43 * MM, TOP_NM - 750_000),"target":target,"via_diameter_nm":600_000,"via_drill_nm":300_000}));
    let scope = json!({"tracks":[a, b]});
    let free = preview(&mut s, scope.clone());
    assert_eq!(free["changed"], true, "without hole-to-copper rule `a` spreads cleanly: {free:#}");

    let board = view(&s).target.board;
    let rules = view(&s).effective_rules().values;
    run(&mut s, crate::SET_RULES, json!({"board":board,"rules":rules,"hole_spacing":{"hole_to_copper_nm":400_000}}));
    let before_counts = findings(&mut s);
    assert_eq!(before_counts["hole_to_copper"], 1, "{before_counts:#}");

    let report = preview(&mut s, scope);
    assert_eq!(report["changed"], false, "{report:#}");
    let row = gap(&report, a, b);
    assert_eq!(row["limit"], json!({"kind":"design_check","finding":"hole_to_copper"}), "{row}");
    assert_eq!(findings(&mut s), before_counts);
}

/// A truncated DRC page cannot prove that no new finding appeared past `MAX_LISTED`, unless the
/// candidate itself has zero findings.
#[test]
fn truncated_design_check_page_refuses_nonempty_candidate() {
    use crate::board::drc::MAX_LISTED;

    let mut s = routed_fixture();
    set_clearance(&mut s);
    let (_, _, target) = net_pads(&s);
    // Add two close vias so the fixture has at least two findings and `Page { limit: 1, .. }`
    // yields a real continuation cursor without depending on the opaque cursor encoding.
    let _ = draw(&mut s, p(40 * MM, TOP_NM), p(46 * MM, TOP_NM));
    run(&mut s, ADD_VIA, json!({"at":p(43 * MM, TOP_NM + 200_000),"target":target,"via_diameter_nm":600_000,"via_drill_nm":300_000}));
    run(&mut s, ADD_VIA, json!({"at":p(45 * MM, TOP_NM + 200_000),"target":target,"via_diameter_nm":600_000,"via_drill_nm":300_000}));
    let rules = view(&s).effective_rules();
    let baseline = view(&s).check_design_resolved(rules.clone(), Page::default());
    assert!(baseline.total >= 2, "expected at least 2 findings, got {}", baseline.total);
    let cursor = view(&s)
        .check_design_resolved(rules, Page { limit: 1, ..Page::default() })
        .next
        .expect("a 1-item page with >= 2 findings must yield a continuation cursor");

    let mut paginated = baseline.clone();
    paginated.next = Some(cursor);
    paginated.total = MAX_LISTED + 1;
    paginated.counts.insert(Kind::Unconnected, MAX_LISTED + 1);

    let mut clean = baseline.clone();
    clean.total = 0;
    clean.counts.clear();
    clean.violations.clear();
    assert!(drc_regression(&paginated, &clean).is_none());

    // Equal counts on truncated pages still cannot prove no new finding past the first page.
    assert!(drc_regression(&paginated, &paginated).is_some());
    assert!(drc_regression(&paginated, &baseline).is_some());
    assert!(drc_regression(&baseline, &paginated).is_some());
}

/// A standalone `pcb.tune_track_length` meander outside any matching group (both on a routed net
/// and on an unassigned trace) keeps its tracks, following legs and measured route length intact
/// while an adjacent parallel track moves away to the target gap.
#[test]
fn a_standalone_tuned_meander_keeps_its_length() {
    use crate::board::route_length::MEASURE_ROUTES;

    let mut s = routed_fixture();
    set_clearance(&mut s);
    let (_, pads, target) = net_pads(&s);
    let ((_, from, a), (_, to, b)) = (pads[0].clone(), pads[2].clone());
    let y = a.y_nm.max(b.y_nm) + 4 * MM;
    let (low_a, low_b) = (p(a.x_nm, y), p(b.x_nm, y));
    let layer = copper_layers(&s)[0];
    run(&mut s, ADD_TRACKS, json!({"layer":layer,"width_nm":WIDTH_NM,"points":[a, low_a, low_b, b]}));
    let middle = between(&s, low_a, low_b);
    let away = if low_a.x_nm < low_b.x_nm { "right" } else { "left" };
    run(
        &mut s,
        TUNE_TRACK_LENGTH,
        json!({
            "track": middle,
            "add_length_nm": 2_000_000,
            "spacing_nm": 600_000,
            "chamfer_nm": 400_000,
            "amplitude_max_nm": 3_000_000,
            "side": away,
        }),
    );
    let measure = |s: &mut Session| {
        s.execute(MEASURE_ROUTES, &json!({"target":target,"from":from,"to":to})).unwrap()["route_length"]["path"]["length_nm"].as_i64().unwrap()
    };
    let tuned_tracks: Vec<Track> = view(&s).tracks().to_vec();
    let before_length = measure(&mut s);
    let top = tuned_tracks
        .iter()
        .filter(|t| t.start.y_nm == t.end.y_nm && t.start.y_nm > y)
        .max_by_key(|t| t.start.y_nm)
        .expect("tuned bump must have a flat horizontal top")
        .clone();
    let top_y = top.start.y_nm;
    let x0 = top.start.x_nm.min(top.end.x_nm);
    let x1 = top.start.x_nm.max(top.end.x_nm);
    let beside = draw(&mut s, p(x0 - MM, top_y + PITCH_NM), p(x1 + MM, top_y + PITCH_NM));
    let checked = findings(&mut s);

    let report = preview(&mut s, json!({}));
    assert_eq!(report["spread"], json!([beside]), "only the outside track may move: {report:#}");
    let skipped = report["skipped"].as_array().unwrap().iter().find(|row| row["reason"] == "length_tuned").expect("tuned route skipped");
    assert!(skipped["tracks"].as_array().unwrap().contains(&json!(top.id)), "{report:#}");
    let applied = spread(&mut s, json!({}), &report["spread"], &report["plan_token"]).unwrap();
    assert_eq!(gap(&applied, top.id, beside)["proposed_gap_nm"], TARGET_NM);
    assert!(tuned_tracks.iter().all(|track| view(&s).tracks().contains(track)), "tuned route copper is untouched");
    assert_eq!(measure(&mut s), before_length, "standalone tuned route length is unchanged");
    assert_eq!(findings(&mut s), checked);

    // Undo restores `beside` to 0.15 mm; locking it leaves both tracks in place and reports both
    // skip reasons (`length_tuned` and `locked`) while keeping the tuned route length unchanged.
    s.apply("edit.undo", &json!({})).unwrap();
    lock(&mut s, beside);
    let blocked = preview(&mut s, json!({}));
    assert_eq!(blocked["changed"], false, "{blocked:#}");
    let row = gap(&blocked, top.id, beside);
    assert_eq!((&row["old_gap_nm"], &row["proposed_gap_nm"]), (&json!(MIN_GAP_NM), &json!(MIN_GAP_NM)), "{row}");
    assert_eq!(row["limit"]["kind"], "fixed_track", "{row}");
    let blocked_tuned = blocked["skipped"].as_array().unwrap().iter().find(|r| r["reason"] == "length_tuned").unwrap();
    assert!(blocked_tuned["tracks"].as_array().unwrap().contains(&json!(top.id)), "{blocked:#}");
    let blocked_locked = blocked["skipped"].as_array().unwrap().iter().find(|r| r["reason"] == "locked").unwrap();
    assert!(blocked_locked["tracks"].as_array().unwrap().contains(&json!(beside)), "{blocked:#}");
    assert_eq!(measure(&mut s), before_length);

    // An unassigned track tuned with add_length_nm is also protected without blocking an unrelated
    // unassigned track beside its bump.
    let mut u = routed_fixture();
    set_clearance(&mut u);
    let base = draw(&mut u, p(40 * MM, 40 * MM), p(55 * MM, 40 * MM));
    run(
        &mut u,
        TUNE_TRACK_LENGTH,
        json!({"track":base,"add_length_nm":2_000_000,"spacing_nm":600_000,"chamfer_nm":400_000,"amplitude_max_nm":3_000_000,"side":"right"}),
    );
    let tuned_unassigned: Vec<Track> = view(&u).tracks().to_vec();
    let u_top =
        tuned_unassigned.iter().filter(|t| t.start.y_nm == t.end.y_nm && t.start.y_nm > 40 * MM).max_by_key(|t| t.start.y_nm).unwrap().clone();
    let ux0 = u_top.start.x_nm.min(u_top.end.x_nm);
    let ux1 = u_top.start.x_nm.max(u_top.end.x_nm);
    let u_beside = draw(&mut u, p(ux0 - MM, u_top.start.y_nm + PITCH_NM), p(ux1 + MM, u_top.start.y_nm + PITCH_NM));
    let u_report = preview(&mut u, json!({}));
    assert_eq!(u_report["spread"], json!([u_beside]), "{u_report:#}");
    spread(&mut u, json!({}), &u_report["spread"], &u_report["plan_token"]).unwrap();
    assert!(tuned_unassigned.iter().all(|track| view(&u).tracks().contains(track)));
}

/// Apply requires a `plan_token` matching the reviewed request, target gap, scope and proposed
/// endpoints (including dependent reshaped legs); mismatches are refused before publishing.
#[test]
fn apply_requires_matching_plan_token_for_request_and_edits() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let a = draw(&mut s, p(40 * MM, TOP_NM), p(50 * MM, TOP_NM));
    let b = draw(&mut s, p(40 * MM, TOP_NM + PITCH_NM), p(50 * MM, TOP_NM + PITCH_NM));
    let scope = json!({"tracks":[a, b]});
    let report = preview(&mut s, scope.clone());
    let (before, revision) = (saved(&s), s.revision());

    // Missing plan_token is refused.
    let missing =
        s.execute(SPREAD_TRACKS, &json!({"tracks":[a, b],"selection":report["spread"],"gap_nm":TARGET_NM,"expected_revision":revision})).unwrap_err();
    assert!(missing.to_string().contains("plan_token"), "{missing}");

    // Supplying plan_token on dry_run is refused.
    let dry_with_token = s
        .execute(
            SPREAD_TRACKS,
            &json!({"tracks":[a, b],"gap_nm":TARGET_NM,"plan_token":report["plan_token"],"dry_run":true,"expected_revision":revision}),
        )
        .unwrap_err();
    assert!(dry_with_token.to_string().contains("plan_token"), "{dry_with_token}");

    // Changing gap_nm from 0.30 mm to 0.45 mm while reusing revision, selection and token is refused.
    let bigger_gap = s
        .execute(
            SPREAD_TRACKS,
            &json!({"tracks":[a, b],"selection":report["spread"],"plan_token":report["plan_token"],"gap_nm":450_000,"expected_revision":revision}),
        )
        .unwrap_err();
    assert!(bigger_gap.to_string().contains("plan_token"), "{bigger_gap}");

    // Changing scope from explicit tracks to whole board while reusing revision, selection and token is refused.
    let other_scope = s
        .execute(
            SPREAD_TRACKS,
            &json!({"selection":report["spread"],"plan_token":report["plan_token"],"gap_nm":TARGET_NM,"expected_revision":revision}),
        )
        .unwrap_err();
    assert!(other_scope.to_string().contains("plan_token"), "{other_scope}");
    assert_eq!((s.revision(), saved(&s) == before), (revision, true), "mismatched applies change nothing");

    // A reshaped leg shared by two independently moving tracks changes endpoints when one mover is
    // omitted, so applying that subset with the full preview's token is refused until re-previewed.
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let layer = copper_layers(&s)[0];
    run(
        &mut s,
        ADD_TRACKS,
        json!({"layer":layer,"width_nm":WIDTH_NM,"points":[p(40 * MM, 40 * MM), p(50 * MM, 40 * MM), p(50 * MM, 45 * MM), p(60 * MM, 45 * MM)]}),
    );
    let h1 = between(&s, p(40 * MM, 40 * MM), p(50 * MM, 40 * MM));
    let leg = between(&s, p(50 * MM, 40 * MM), p(50 * MM, 45 * MM));
    let h2 = between(&s, p(50 * MM, 45 * MM), p(60 * MM, 45 * MM));
    let g1 = draw(&mut s, p(40 * MM, 40 * MM + PITCH_NM), p(48 * MM, 40 * MM + PITCH_NM));
    let g2 = draw(&mut s, p(52 * MM, 45 * MM - PITCH_NM), p(60 * MM, 45 * MM - PITCH_NM));
    lock(&mut s, g1);
    lock(&mut s, g2);

    let scope = json!({"tracks":[h1, h2, leg, g1, g2]});
    let full = preview(&mut s, scope.clone());
    let mut expected_spread = [h1, h2];
    expected_spread.sort();
    assert_eq!(full["spread"], json!(expected_spread), "{full:#}");
    let (before, revision) = (saved(&s), s.revision());
    let refusal = spread(&mut s, scope.clone(), &json!([h1]), &full["plan_token"]).unwrap_err();
    assert!(refusal.contains("dependent track's endpoints"), "{refusal}");
    assert_eq!((s.revision(), saved(&s) == before), (revision, true));

    // Previewing that reduced selection returns a token matching the reshaped leg's exact endpoints.
    let reduced =
        run(&mut s, SPREAD_TRACKS, json!({"tracks":[h1, h2, leg, g1, g2],"selection":[h1],"gap_nm":TARGET_NM,"dry_run":true}))["spread_tracks"]
            .clone();
    assert_ne!(reduced["plan_token"], full["plan_token"]);
    spread(&mut s, scope, &json!([h1]), &reduced["plan_token"]).unwrap();
    assert_eq!(ends(&s, h1), [p(40 * MM, 40 * MM - MIN_GAP_NM), p(50 * MM, 40 * MM - MIN_GAP_NM)]);
    assert_eq!(ends(&s, h2), [p(50 * MM, 45 * MM), p(60 * MM, 45 * MM)]);
    assert_eq!(ends(&s, leg), [p(50 * MM, 40 * MM - MIN_GAP_NM), p(50 * MM, 45 * MM)]);
}

/// Selecting only one half of a split opening is refused so a gap never opens partway or shifts
/// again on repeat; independent exclusions still proceed and repeat as a no-op.
#[test]
fn a_partial_split_selection_is_refused_and_independent_pairs_stay_stable() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let a = draw(&mut s, p(40 * MM, TOP_NM), p(50 * MM, TOP_NM));
    let b = draw(&mut s, p(40 * MM, TOP_NM + PITCH_NM), p(50 * MM, TOP_NM + PITCH_NM));
    let scope = json!({"tracks":[a, b]});
    let report = preview(&mut s, scope.clone());
    let (before, revision) = (saved(&s), s.revision());

    // Selecting only one half of the 75 um + 75 um split is refused on both dry_run and apply.
    let partial_preview = s
        .execute(SPREAD_TRACKS, &json!({"tracks":[a, b],"selection":[a],"gap_nm":TARGET_NM,"dry_run":true,"expected_revision":revision}))
        .unwrap_err()
        .to_string();
    assert!(partial_preview.contains("only open partway"), "{partial_preview}");
    let partial_apply = spread(&mut s, scope, &json!([a]), &report["plan_token"]).unwrap_err();
    assert!(partial_apply.contains("only open partway"), "{partial_apply}");
    assert_eq!((s.revision(), saved(&s) == before), (revision, true));

    // Add a second independent pair far away: selecting one complete pair succeeds, leaves the
    // other pair untouched with `not_selected`, and repeating the selected pair (both in the
    // narrowed scope and in the unchanged four-track scope where `[c, d]` still needs spreading)
    // returns a no-op without modifying the board, revision or Undo history.
    let c = draw(&mut s, p(40 * MM, TOP_NM + 5 * MM), p(50 * MM, TOP_NM + 5 * MM));
    let d = draw(&mut s, p(40 * MM, TOP_NM + 5 * MM + PITCH_NM), p(50 * MM, TOP_NM + 5 * MM + PITCH_NM));
    let both = json!({"tracks":[a, b, c, d]});
    let pre_apply = saved(&s);
    let full = preview(&mut s, both.clone());
    let applied = spread(&mut s, both.clone(), &json!([a, b]), &full["plan_token"]).unwrap();
    assert_eq!(gap(&applied, a, b)["proposed_gap_nm"], TARGET_NM);
    assert_eq!(gap(&applied, c, d)["proposed_gap_nm"], MIN_GAP_NM);
    assert_eq!(gap(&applied, c, d)["limit"]["kind"], "not_selected");
    assert_eq!(ends(&s, c), [p(40 * MM, TOP_NM + 5 * MM), p(50 * MM, TOP_NM + 5 * MM)]);
    assert_eq!(ends(&s, d), [p(40 * MM, TOP_NM + 5 * MM + PITCH_NM), p(50 * MM, TOP_NM + 5 * MM + PITCH_NM)]);

    let after_apply = saved(&s);
    let after_rev = s.revision();
    let repeat_four_preview =
        run(&mut s, SPREAD_TRACKS, json!({"tracks":[a, b, c, d],"selection":[a, b],"gap_nm":TARGET_NM,"dry_run":true}))["spread_tracks"].clone();
    assert_eq!(
        (&repeat_four_preview["changed"], &repeat_four_preview["changes"], &repeat_four_preview["selected"]),
        (&json!(false), &json!([]), &json!([])),
        "{repeat_four_preview:#}"
    );
    let pending_row = gap(&repeat_four_preview, c, d);
    assert_eq!(
        (&pending_row["old_gap_nm"], &pending_row["proposed_gap_nm"], &pending_row["limit"]["kind"]),
        (&json!(MIN_GAP_NM), &json!(MIN_GAP_NM), &json!("not_selected")),
        "{pending_row}"
    );

    let repeat_four_applied = spread(&mut s, both.clone(), &json!([a, b]), &repeat_four_preview["plan_token"]).unwrap();
    assert_eq!(
        (&repeat_four_applied["changed"], &repeat_four_applied["changes"], &repeat_four_applied["selected"]),
        (&json!(false), &json!([]), &json!([])),
        "{repeat_four_applied:#}"
    );
    assert_eq!((s.revision(), saved(&s) == after_apply), (after_rev, true));

    // Applying `[a, b]` with a fresh full-scope preview token at the new revision is also a no-op.
    let fresh_full = preview(&mut s, both.clone());
    let repeat_full_token = spread(&mut s, both.clone(), &json!([a, b]), &fresh_full["plan_token"]).unwrap();
    assert_eq!(
        (&repeat_full_token["changed"], &repeat_full_token["changes"], &repeat_full_token["selected"]),
        (&json!(false), &json!([]), &json!([])),
        "{repeat_full_token:#}"
    );
    assert_eq!((s.revision(), saved(&s) == after_apply), (after_rev, true));
    assert_eq!(ends(&s, c), [p(40 * MM, TOP_NM + 5 * MM), p(50 * MM, TOP_NM + 5 * MM)]);
    assert_eq!(ends(&s, d), [p(40 * MM, TOP_NM + 5 * MM + PITCH_NM), p(50 * MM, TOP_NM + 5 * MM + PITCH_NM)]);

    // Partial openings and mixed completed + moving selections are still refused cleanly.
    let partial_cd = spread(&mut s, both.clone(), &json!([c]), &fresh_full["plan_token"]).unwrap_err();
    assert!(partial_cd.contains("only open partway"), "{partial_cd}");
    let mixed_err = spread(&mut s, both, &json!([a, c, d]), &fresh_full["plan_token"]).unwrap_err();
    assert!(mixed_err.contains("do not move in this preview"), "{mixed_err}");
    assert_eq!((s.revision(), saved(&s) == after_apply), (after_rev, true));

    let repeat = preview(&mut s, json!({"tracks":[a, b]}));
    assert_eq!((&repeat["changed"], &repeat["spread"], &repeat["gaps"]), (&json!(false), &json!([]), &json!([])), "{repeat:#}");

    // Undo still restores the pre-apply board in one step.
    s.apply("edit.undo", &json!({})).unwrap();
    assert!(saved(&s) == pre_apply);
}

/// Initially wider gaps that change when a track is pushed along (such as 0.15 mm / 0.35 mm to a
/// 0.30 mm target) are reported with both sizes, track IDs and nets in full and reduced previews.
#[test]
fn changed_initially_wider_gaps_are_reported() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let t0 = draw(&mut s, p(40 * MM, TOP_NM), p(50 * MM, TOP_NM));
    let t1 = draw(&mut s, p(40 * MM, TOP_NM + PITCH_NM), p(50 * MM, TOP_NM + PITCH_NM));
    let t2 = draw(&mut s, p(40 * MM, TOP_NM + PITCH_NM + WIDTH_NM + 350_000), p(50 * MM, TOP_NM + PITCH_NM + WIDTH_NM + 350_000));
    let scope = json!({"tracks":[t0, t1, t2]});
    let report = preview(&mut s, scope);
    assert_eq!(report["gaps"].as_array().unwrap().len(), 2, "{report:#}");
    let first = gap(&report, t0, t1);
    assert_eq!(
        (&first["old_gap_nm"], &first["proposed_gap_nm"], &first["reached_target"]),
        (&json!(150_000), &json!(300_000), &json!(true)),
        "{first}"
    );
    let second = gap(&report, t1, t2);
    assert_eq!(
        (&second["old_gap_nm"], &second["proposed_gap_nm"], &second["reached_target"], &second["limit"]),
        (&json!(350_000), &json!(300_000), &json!(true), &Value::Null),
        "{second}"
    );
    assert_eq!(second["nets"], json!([null, null]), "{second}");

    // Add an independent pair and verify the changed 0.35 -> 0.30 mm gap is also reported in a
    // reduced preview and on apply.
    let u0 = draw(&mut s, p(40 * MM, TOP_NM + 5 * MM), p(50 * MM, TOP_NM + 5 * MM));
    let u1 = draw(&mut s, p(40 * MM, TOP_NM + 5 * MM + PITCH_NM), p(50 * MM, TOP_NM + 5 * MM + PITCH_NM));
    let reduced = run(
        &mut s,
        SPREAD_TRACKS,
        json!({"tracks":[t0, t1, t2, u0, u1],"selection":[t0, t1, t2],"gap_nm":TARGET_NM,"dry_run":true}),
    )["spread_tracks"]
        .clone();
    let reduced_second = gap(&reduced, t1, t2);
    assert_eq!((&reduced_second["old_gap_nm"], &reduced_second["proposed_gap_nm"]), (&json!(350_000), &json!(300_000)), "{reduced_second}");
    assert_eq!(gap(&reduced, u0, u1)["limit"]["kind"], "not_selected");

    let applied = spread(&mut s, json!({"tracks":[t0, t1, t2, u0, u1]}), &json!([t0, t1, t2]), &reduced["plan_token"]).unwrap();
    let applied_second = gap(&applied, t1, t2);
    assert_eq!((&applied_second["old_gap_nm"], &applied_second["proposed_gap_nm"]), (&json!(350_000), &json!(300_000)), "{applied_second}");

    // Directly facing neighbors well beyond `target + shift` (0.15 mm / 0.50 mm -> 0.30 mm / 0.425 mm,
    // outside the 0.375 mm target+shift radius) are also reported in full preview, reduced preview and apply.
    let mut wide = routed_fixture();
    set_clearance(&mut wide);
    let w0 = draw(&mut wide, p(40 * MM, TOP_NM), p(50 * MM, TOP_NM));
    let w1 = draw(&mut wide, p(40 * MM, TOP_NM + PITCH_NM), p(50 * MM, TOP_NM + PITCH_NM));
    let w2 = draw(&mut wide, p(40 * MM, TOP_NM + PITCH_NM + WIDTH_NM + 500_000), p(50 * MM, TOP_NM + PITCH_NM + WIDTH_NM + 500_000));
    let full_wide = preview(&mut wide, json!({"tracks":[w0, w1, w2]}));
    assert_eq!(full_wide["gaps"].as_array().unwrap().len(), 2, "{full_wide:#}");
    let far_gap = gap(&full_wide, w1, w2);
    assert_eq!(
        (&far_gap["old_gap_nm"], &far_gap["proposed_gap_nm"], &far_gap["reached_target"], &far_gap["limit"]),
        (&json!(500_000), &json!(425_000), &json!(true), &Value::Null),
        "{far_gap}"
    );

    let v0 = draw(&mut wide, p(40 * MM, TOP_NM + 5 * MM), p(50 * MM, TOP_NM + 5 * MM));
    let v1 = draw(&mut wide, p(40 * MM, TOP_NM + 5 * MM + PITCH_NM), p(50 * MM, TOP_NM + 5 * MM + PITCH_NM));
    let reduced_wide =
        run(&mut wide, SPREAD_TRACKS, json!({"tracks":[w0, w1, w2, v0, v1],"selection":[w0, w1],"gap_nm":TARGET_NM,"dry_run":true}))["spread_tracks"]
            .clone();
    let reduced_far = gap(&reduced_wide, w1, w2);
    assert_eq!((&reduced_far["old_gap_nm"], &reduced_far["proposed_gap_nm"]), (&json!(500_000), &json!(425_000)), "{reduced_far}");

    let applied_wide = spread(&mut wide, json!({"tracks":[w0, w1, w2, v0, v1]}), &json!([w0, w1]), &reduced_wide["plan_token"]).unwrap();
    let applied_far = gap(&applied_wide, w1, w2);
    assert_eq!((&applied_far["old_gap_nm"], &applied_far["proposed_gap_nm"]), (&json!(500_000), &json!(425_000)), "{applied_far}");
}

/// Dense parallel locked tracks hit `CapExceeded` early while enumerating pairs, before
/// materializing quadratic candidate/limit/JSON tables, leaving board and history untouched.
#[test]
fn dense_locked_tracks_hit_early_report_cap() {
    let make_dense = |count: usize| {
        let mut s = routed_fixture();
        set_clearance(&mut s);
        let layer = copper_layers(&s)[0];
        let mut project = (*s.snapshot().unwrap()).clone();
        let board = Arc::make_mut(&mut project.board);
        board.tracks.reserve(count);
        for i in 0..count {
            let y = 20 * MM + (i as i64) * 200_000;
            board.tracks.push(Track {
                id: Uuid::from_u128(0x1000_0000 + i as u128),
                layer,
                start: p(40 * MM, y),
                end: p(50 * MM, y),
                width_nm: 100_000,
                locked: true,
            });
        }
        board.tracks.sort_by_key(|track| track.id);
        s.open_snapshot(Arc::new(project));
        s
    };

    // Exercise early cap refusal with a small injected byte budget (2,048 bytes -> 9 gap rows) on
    // 50 dense locked tracks (1,225 tight pairs).
    let mut s = make_dense(50);
    let _ = draw(&mut s, p(10 * MM, 10 * MM), p(12 * MM, 10 * MM));
    let state_current = saved(&s);
    let _ = draw(&mut s, p(10 * MM, 12 * MM), p(12 * MM, 12 * MM));
    let state_redo = saved(&s);
    s.apply("edit.undo", &json!({})).unwrap();
    let revision = s.revision();
    let params = json!({"gap_nm": 900 * MM, "dry_run": true, "expected_revision": revision});
    let err = s.spread_tracks_with_budget(&params, 2_048).unwrap_err();
    assert!(matches!(err, CommandError::CapExceeded(_)), "{err}");
    assert_eq!((s.revision(), saved(&s) == state_current), (revision, true));
    assert_eq!(s.inspect()["can_redo"], true);
    s.apply("edit.redo", &json!({})).unwrap();
    assert!(saved(&s) == state_redo);

    // Exercise the production 15 MiB budget on 500 dense locked tracks (124,750 pairs > 71,493).
    let mut large = make_dense(500);
    let large_before = saved(&large);
    let large_rev = large.revision();
    let err = large.execute(SPREAD_TRACKS, &json!({"gap_nm": 900 * MM, "dry_run": true, "expected_revision": large_rev})).unwrap_err();
    assert!(matches!(err, CommandError::CapExceeded(_)), "{err}");
    assert_eq!((large.revision(), saved(&large) == large_before), (large_rev, true));
}

/// Abandoning a preview, stale revisions, mismatched tokens/parameters, unsafe selections and
/// partial split selections leave both Undo and Redo history entries completely intact.
#[test]
fn preview_abandonment_and_refused_applies_preserve_undo_and_redo_history() {
    let (mut s, tracks) = three_tracks();
    outline_square(&mut s, 30, 40, 40);
    let f0 = draw(&mut s, p(40 * MM, 55 * MM), p(50 * MM, 55 * MM));
    let f1 = draw(&mut s, p(40 * MM, 55 * MM + PITCH_NM), p(50 * MM, 55 * MM + PITCH_NM));

    // Seed Undo (before marker1) and Redo (marker2) stacks around `state_current`.
    let state_undo = saved(&s);
    let _marker1 = draw(&mut s, p(32 * MM, 65 * MM), p(35 * MM, 65 * MM));
    let state_current = saved(&s);
    let _marker2 = draw(&mut s, p(32 * MM, 67 * MM), p(35 * MM, 67 * MM));
    let state_redo = saved(&s);
    s.apply("edit.undo", &json!({})).unwrap();
    assert!(saved(&s) == state_current);
    assert_eq!((&s.inspect()["can_undo"], &s.inspect()["can_redo"]), (&json!(true), &json!(true)));
    let revision = s.revision();

    // 1. Abandon a dry-run preview without applying it.
    let scope = json!({"tracks":tracks});
    let report = preview(&mut s, scope.clone());
    assert_eq!(report["changed"], true);

    // 2. Stale revision apply.
    let stale = s
        .execute(
            SPREAD_TRACKS,
            &json!({"tracks":tracks,"selection":report["spread"],"plan_token":report["plan_token"],"gap_nm":TARGET_NM,"expected_revision":revision - 1}),
        )
        .unwrap_err();
    assert!(matches!(stale, CommandError::StaleRevision { .. }), "{stale}");

    // 3. Mismatched gap_nm / plan_token apply.
    let mismatch = s
        .execute(
            SPREAD_TRACKS,
            &json!({"tracks":tracks,"selection":report["spread"],"plan_token":report["plan_token"],"gap_nm":450_000,"expected_revision":revision}),
        )
        .unwrap_err();
    assert!(matches!(mismatch, CommandError::InvalidParams(_)), "{mismatch}");

    // 4. Unsafe selection apply (tracks[1] without pushed tracks[2]).
    let unsafe_err = spread(&mut s, scope, &json!([tracks[1]]), &report["plan_token"]).unwrap_err();
    assert!(unsafe_err.contains("not safe together"), "{unsafe_err}");

    // 5. Partial split-opening apply (only f0 of the free pair [f0, f1]).
    let pair_scope = json!({"tracks":[f0, f1]});
    let pair_report = preview(&mut s, pair_scope.clone());
    let partial_err = spread(&mut s, pair_scope, &json!([f0]), &pair_report["plan_token"]).unwrap_err();
    assert!(partial_err.contains("only open partway"), "{partial_err}");

    // Verify revision, current board, and full traversal of both Redo and Undo history.
    assert_eq!(s.revision(), revision);
    assert!(saved(&s) == state_current);
    assert_eq!((&s.inspect()["can_undo"], &s.inspect()["can_redo"]), (&json!(true), &json!(true)));
    s.apply("edit.redo", &json!({})).unwrap();
    assert!(saved(&s) == state_redo, "Redo entry survived abandoned preview and all refusals");
    s.apply("edit.undo", &json!({})).unwrap();
    assert!(saved(&s) == state_current);
    s.apply("edit.undo", &json!({})).unwrap();
    assert!(saved(&s) == state_undo, "Undo entry survived abandoned preview and all refusals");
    s.apply("edit.redo", &json!({})).unwrap();
    assert!(saved(&s) == state_current);
}

/// A legal same-net spur at the base of a standalone tuned meander bump breaks the degree-2 chain
/// yet must still protect the tuned bump's length and endpoints from spreading.
#[test]
fn a_standalone_tuned_bump_with_base_spur_keeps_its_length() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let base = draw(&mut s, p(40 * MM, 40 * MM), p(55 * MM, 40 * MM));
    run(
        &mut s,
        TUNE_TRACK_LENGTH,
        json!({"track":base,"add_length_nm":2_000_000,"spacing_nm":600_000,"chamfer_nm":400_000,"amplitude_max_nm":3_000_000,"side":"right"}),
    );
    // Find the first baseline/chamfer joint on the entry baseline segment at y = 40 mm and add a
    // legal spur away from the bump (toward y < 40 mm).
    let entry_joint = view(&s)
        .tracks()
        .iter()
        .filter(|t| t.start.y_nm == 40 * MM && t.end.y_nm == 40 * MM && (t.start.x_nm == 40 * MM || t.end.x_nm == 40 * MM))
        .map(|t| if t.start.x_nm == 40 * MM { t.end } else { t.start })
        .next()
        .expect("tuned bump must have an entry baseline segment");
    let _spur = draw(&mut s, entry_joint, p(entry_joint.x_nm, entry_joint.y_nm - 2 * MM));
    let tuned_tracks: Vec<Track> = view(&s).tracks().to_vec();
    let total_length = |session: &Session| -> f64 {
        tuned_tracks
            .iter()
            .map(|orig| {
                let current = view(session).tracks().iter().find(|t| t.id == orig.id).unwrap();
                ((current.end.x_nm - current.start.x_nm) as f64).hypot((current.end.y_nm - current.start.y_nm) as f64)
            })
            .sum()
    };
    let before_length = total_length(&s);
    let top = tuned_tracks
        .iter()
        .filter(|t| t.start.y_nm == t.end.y_nm && t.start.y_nm > 40 * MM)
        .max_by_key(|t| t.start.y_nm)
        .expect("tuned bump must have a horizontal top")
        .clone();
    let x0 = top.start.x_nm.min(top.end.x_nm);
    let x1 = top.start.x_nm.max(top.end.x_nm);
    let beside = draw(&mut s, p(x0 - MM, top.start.y_nm + PITCH_NM), p(x1 + MM, top.start.y_nm + PITCH_NM));

    let report = preview(&mut s, json!({}));
    assert_eq!(report["spread"], json!([beside]), "only the outside track may move: {report:#}");
    let skipped = report["skipped"].as_array().unwrap().iter().find(|r| r["reason"] == "length_tuned").expect("tuned route skipped");
    assert!(skipped["tracks"].as_array().unwrap().contains(&json!(top.id)), "{report:#}");
    let applied = spread(&mut s, json!({}), &report["spread"], &report["plan_token"]).unwrap();
    assert_eq!(gap(&applied, top.id, beside)["proposed_gap_nm"], TARGET_NM);
    assert!(tuned_tracks.iter().all(|track| view(&s).tracks().contains(track)), "tuned endpoints untouched");
    assert!((total_length(&s) - before_length).abs() < 1e-6, "tuned length unchanged");

    // Undo and lock the outside track: both stay fixed and report `length_tuned` and `locked`.
    s.apply("edit.undo", &json!({})).unwrap();
    lock(&mut s, beside);
    let blocked = preview(&mut s, json!({}));
    assert_eq!(blocked["changed"], false, "{blocked:#}");
    let row = gap(&blocked, top.id, beside);
    assert_eq!((&row["old_gap_nm"], &row["proposed_gap_nm"]), (&json!(MIN_GAP_NM), &json!(MIN_GAP_NM)), "{row}");
    assert_eq!(row["limit"]["kind"], "fixed_track", "{row}");
    let skipped_tuned = blocked["skipped"].as_array().unwrap().iter().find(|r| r["reason"] == "length_tuned").unwrap();
    assert!(skipped_tuned["tracks"].as_array().unwrap().contains(&json!(top.id)), "{blocked:#}");
    let skipped_locked = blocked["skipped"].as_array().unwrap().iter().find(|r| r["reason"] == "locked").unwrap();
    assert!(skipped_locked["tracks"].as_array().unwrap().contains(&json!(beside)), "{blocked:#}");
    assert!((total_length(&s) - before_length).abs() < 1e-6);
}

/// Splitting a straight leg (such as a vertical riser) of a standalone tuned meander bump into
/// consecutive identical-width collinear segments preserves geometry and length, so the bump must
/// remain protected as `length_tuned` and only the outside neighbor may move.
#[test]
fn a_standalone_tuned_bump_with_subdivided_riser_keeps_its_length() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let base = draw(&mut s, p(40 * MM, 40 * MM), p(55 * MM, 40 * MM));
    run(
        &mut s,
        TUNE_TRACK_LENGTH,
        json!({"track":base,"add_length_nm":2_400_000,"spacing_nm":600_000,"chamfer_nm":400_000,"amplitude_max_nm":3_000_000,"side":"right"}),
    );
    let before_split_count = view(&s).tracks().len();
    let riser = view(&s)
        .tracks()
        .iter()
        .filter(|t| t.start.x_nm == t.end.x_nm && t.start.y_nm != t.end.y_nm)
        .min_by_key(|t| t.start.x_nm)
        .expect("tuned bump must have a vertical riser")
        .clone();
    let mid = p(riser.start.x_nm, (riser.start.y_nm + riser.end.y_nm) / 2);
    assert_ne!(mid, riser.start);
    assert_ne!(mid, riser.end);
    let replaced = run(&mut s, REPLACE_TRACK_PATH, json!({"tracks":[riser.id],"points":[riser.start, mid, riser.end]}));
    let split_ids: Vec<Uuid> = serde_json::from_value(replaced["replace_track_path"]["added"].clone()).unwrap();
    assert_eq!(split_ids.len(), 2);
    assert_eq!(view(&s).tracks().len(), before_split_count + 1);

    let tuned_tracks: Vec<Track> = view(&s).tracks().to_vec();
    let total_length = |session: &Session| -> f64 {
        tuned_tracks
            .iter()
            .map(|orig| {
                let current = view(session).tracks().iter().find(|t| t.id == orig.id).unwrap();
                ((current.end.x_nm - current.start.x_nm) as f64).hypot((current.end.y_nm - current.start.y_nm) as f64)
            })
            .sum()
    };
    let before_length = total_length(&s);
    let top = tuned_tracks
        .iter()
        .filter(|t| t.start.y_nm == t.end.y_nm && t.start.y_nm > 40 * MM)
        .max_by_key(|t| t.start.y_nm)
        .expect("tuned bump must have a flat horizontal top")
        .clone();
    let x0 = top.start.x_nm.min(top.end.x_nm);
    let x1 = top.start.x_nm.max(top.end.x_nm);
    let beside = draw(&mut s, p(x0 - MM, top.start.y_nm + PITCH_NM), p(x1 + MM, top.start.y_nm + PITCH_NM));

    let report = preview(&mut s, json!({}));
    assert_eq!(report["spread"], json!([beside]), "only the outside neighbor may move: {report:#}");
    let skipped = report["skipped"].as_array().unwrap().iter().find(|r| r["reason"] == "length_tuned").expect("subdivided tuned bump skipped");
    let skipped_tracks = skipped["tracks"].as_array().unwrap();
    assert!(skipped_tracks.contains(&json!(top.id)), "{report:#}");
    for split_id in &split_ids {
        assert!(skipped_tracks.contains(&json!(split_id)), "subdivided riser piece {split_id} protected: {report:#}");
    }

    let applied = spread(&mut s, json!({}), &report["spread"], &report["plan_token"]).unwrap();
    assert_eq!(gap(&applied, top.id, beside)["proposed_gap_nm"], TARGET_NM);
    assert!(tuned_tracks.iter().all(|track| view(&s).tracks().contains(track)), "tuned route endpoints untouched");
    assert!((total_length(&s) - before_length).abs() < 1e-6, "tuned route length unchanged");

    s.apply("edit.undo", &json!({})).unwrap();
    lock(&mut s, beside);
    let blocked = preview(&mut s, json!({}));
    assert_eq!(blocked["changed"], false, "{blocked:#}");
    let row = gap(&blocked, top.id, beside);
    assert_eq!((&row["old_gap_nm"], &row["proposed_gap_nm"]), (&json!(MIN_GAP_NM), &json!(MIN_GAP_NM)), "{row}");
    assert_eq!(row["limit"]["kind"], "fixed_track", "{row}");
    let skipped_tuned = blocked["skipped"].as_array().unwrap().iter().find(|r| r["reason"] == "length_tuned").unwrap();
    assert!(skipped_tuned["tracks"].as_array().unwrap().contains(&json!(top.id)), "{blocked:#}");
    let skipped_locked = blocked["skipped"].as_array().unwrap().iter().find(|r| r["reason"] == "locked").unwrap();
    assert!(skipped_locked["tracks"].as_array().unwrap().contains(&json!(beside)), "{blocked:#}");
    assert!((total_length(&s) - before_length).abs() < 1e-6);
}

/// Reduced selections never commit orphan pushes whose cause was excluded and never push a gap
/// past the target on first pass or repeat.
#[test]
fn reduced_selection_never_commits_orphan_pushes_or_overshoots() {
    // 1. Gaps 0.15 mm and 0.30 mm: selecting only the third track (which the full plan only pushes
    // because the middle track splits the first gap) is a no-op rather than widening to 0.375 mm.
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let a = draw(&mut s, p(40 * MM, TOP_NM), p(50 * MM, TOP_NM));
    let b = draw(&mut s, p(40 * MM, TOP_NM + PITCH_NM), p(50 * MM, TOP_NM + PITCH_NM));
    let c = draw(&mut s, p(40 * MM, TOP_NM + PITCH_NM + WIDTH_NM + TARGET_NM), p(50 * MM, TOP_NM + PITCH_NM + WIDTH_NM + TARGET_NM));
    let scope = json!({"tracks":[a, b, c]});
    let full = preview(&mut s, scope.clone());
    assert!(full["spread"].as_array().unwrap().contains(&json!(c)), "{full:#}");
    let (before, revision) = (saved(&s), s.revision());
    let reduced = run(&mut s, SPREAD_TRACKS, json!({"tracks":[a, b, c],"selection":[c],"gap_nm":TARGET_NM,"dry_run":true}))["spread_tracks"].clone();
    assert_eq!((&reduced["changed"], &reduced["changes"], &reduced["selected"]), (&json!(false), &json!([]), &json!([])), "{reduced:#}");
    let applied = spread(&mut s, scope, &json!([c]), &reduced["plan_token"]).unwrap();
    assert_eq!((&applied["changed"], &applied["changes"]), (&json!(false), &json!([])), "{applied:#}");
    assert_eq!((s.revision(), saved(&s) == before), (revision, true));

    // 2. Four tracks at 0.15 mm / 0.15 mm / 0.15 mm: selecting only the last track would overshoot
    // its gap to 0.375 mm if it kept its 225 um full-plan shift, so it is refused cleanly.
    let mut four = routed_fixture();
    set_clearance(&mut four);
    let t = [0, 1, 2, 3].map(|row| draw(&mut four, p(40 * MM, TOP_NM + row * PITCH_NM), p(50 * MM, TOP_NM + row * PITCH_NM)));
    let four_scope = json!({"tracks":t});
    let four_full = preview(&mut four, four_scope.clone());
    let (four_before, four_rev) = (saved(&four), four.revision());
    let err = spread(&mut four, four_scope, &json!([t[3]]), &four_full["plan_token"]).unwrap_err();
    assert!(err.contains("depends on excluded tracks"), "{err}");
    assert_eq!((four.revision(), saved(&four) == four_before), (four_rev, true));
}

/// When a corner leg lengthens and newly overlaps a stationary parallel track below the target
/// gap, both preview and apply report that newly facing gap (`old_gap_nm: null`) and its blocker.
#[test]
fn reshaped_leg_newly_facing_blocked_gap_is_reported() {
    let mut s = routed_fixture();
    set_clearance(&mut s);
    let a = draw(&mut s, p(40 * MM, 40 * MM), p(50 * MM, 40 * MM));
    let b = draw(&mut s, p(40 * MM, 40 * MM + PITCH_NM), p(48 * MM, 40 * MM + PITCH_NM));
    let leg = draw(&mut s, p(50 * MM, 40 * MM), p(50 * MM, 44 * MM));
    let cont = draw(&mut s, p(50 * MM, 44 * MM), p(50 * MM, 46 * MM));
    let c = draw(&mut s, p(50_400_000, 36 * MM), p(50_400_000, 39_970_000));
    lock(&mut s, c);

    let scope = json!({"tracks":[a, b, leg, cont, c]});
    let report = preview(&mut s, scope.clone());
    assert_eq!(report["changed"], true, "{report:#}");
    let horiz = gap(&report, a, b);
    assert_eq!(
        (&horiz["old_gap_nm"], &horiz["proposed_gap_nm"], &horiz["reached_target"]),
        (&json!(MIN_GAP_NM), &json!(TARGET_NM), &json!(true)),
        "{horiz}"
    );
    let newly_facing = gap(&report, leg, c);
    assert_eq!(newly_facing["old_gap_nm"], Value::Null, "tracks did not overlap before: {newly_facing}");
    assert_eq!(newly_facing["proposed_gap_nm"], json!(200_000), "{newly_facing}");
    assert_eq!(newly_facing["reached_target"], json!(false), "{newly_facing}");
    assert_eq!(newly_facing["limit"]["kind"], json!("fixed_track"), "{newly_facing}");

    let applied = spread(&mut s, scope, &report["spread"], &report["plan_token"]).unwrap();
    let applied_facing = gap(&applied, leg, c);
    assert_eq!(
        (&applied_facing["old_gap_nm"], &applied_facing["proposed_gap_nm"], &applied_facing["reached_target"], &applied_facing["limit"]["kind"]),
        (&Value::Null, &json!(200_000), &json!(false), &json!("fixed_track")),
        "{applied_facing}"
    );
    assert_eq!(ends(&s, leg), [p(50 * MM, 40 * MM - MIN_GAP_NM / 2), p(50 * MM, 44 * MM)]);
}
