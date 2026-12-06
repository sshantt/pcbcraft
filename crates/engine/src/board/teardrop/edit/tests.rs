use super::*;
use crate::{
    ADD_TRACKS, ADD_VIA, CommandError, Session,
    board::{
        geometry::Contour,
        teardrop::{Length, Parameters, ViaTeardrop},
        track::tests::{copper_layers, routed_fixture, view},
    },
    persistence::encode_documents,
    schematic::Point,
};
use serde_json::{Value, json};

/// A synthetic via and route. All copper enters the fixture through the shared commands.
fn fixture(count: i64, with_obstacles: bool) -> (Session, Vec<ViaTeardrop>, Vec<(Uuid, Contour)>) {
    let mut session = routed_fixture();
    let layer = copper_layers(&session)[0];
    let mut intents = Vec::new();
    let mut obstacles = Vec::new();
    for i in 0..count {
        let y_nm = 20_000_000 + i * 2_000_000;
        let center = Point { x_nm: 0, y_nm };
        let end = Point { x_nm: 600_000, y_nm };
        session
            .apply(ADD_VIA, &json!({"at":center,"via_diameter_nm":500_000,"via_drill_nm":300_000,"expected_revision":session.revision()}))
            .unwrap();
        add_track(&mut session, layer, center, end);
        let board = view(&session);
        intents.push(ViaTeardrop {
            id: Uuid::from_u128((i + 1) as u128),
            board: board.target,
            via: board.vias().iter().find(|via| via.at == center).unwrap().id,
            track: board.tracks().iter().find(|track| track.start == center).unwrap().id,
            parameters: Parameters { length: Length::Percent(20), max_length_nm: None, width_pct: 80, max_width_nm: None },
        });
        if with_obstacles && (i == 1 || i == 7) {
            let start = Point { x_nm: 260_000, y_nm: y_nm - 220_000 };
            let end = Point { x_nm: start.x_nm, y_nm: start.y_nm - 50_000 };
            add_track(&mut session, layer, start, end);
            let track = view(&session).tracks().iter().find(|track| track.start == start).unwrap();
            obstacles.push((track.id, Contour::segment(track.start, track.end, track.width_nm).unwrap()));
        }
    }
    (session, intents, obstacles)
}

/// Add one segment with an explicit width; neither the test nor planner edits model fields.
fn add_track(session: &mut Session, layer: Uuid, start: Point, end: Point) {
    session.apply(ADD_TRACKS, &json!({"layer":layer,"width_nm":100_000,"points":[start,end],"expected_revision":session.revision()})).unwrap();
}

/// Ten vias give eight additions and two reports with real obstacle references and measured gaps.
/// The narrow test evaluator checks only the fixture's two obstacle tracks, not all board rules.
#[test]
fn ten_vias_report_two_clearance_blocks() {
    let (session, intents, obstacles) = fixture(10, true);
    let board = view(&session);
    let before = encode_documents(session.snapshot().unwrap()).unwrap();
    let revision = session.revision();
    let edits: Vec<_> = intents.iter().rev().copied().map(|intent| Edit::Add(intent.into())).collect();
    let mut seen = Vec::new();
    let diff = plan(board, &[], &edits, |addition, retained, accepted| {
        assert!(retained.is_empty());
        assert!(accepted.iter().all(|prior| prior.intent.record.id < addition.intent.record.id));
        seen.push(addition.intent.record.id);
        let quad = &addition.copper.contour;
        let block = obstacles.iter().find_map(|(id, obstacle)| {
            let actual_nm = quad.gap(obstacle);
            // Fixture policy only: the flank leaves 32 µm while the original via and track clear 35 µm.
            (actual_nm < 35_000.).then(|| RuleBlock { rule: Rule::CopperClearance, other_object: id.to_string(), required_nm: 35_000, actual_nm })
        });
        Ok::<_, ()>(block)
    })
    .unwrap();
    assert_eq!(seen, intents.iter().map(|intent| intent.id).collect::<Vec<_>>());
    let expected: Vec<_> = intents.iter().enumerate().filter(|(i, _)| *i != 1 && *i != 7).map(|(_, intent)| Intent::from(*intent)).collect();
    assert_eq!(diff.added.iter().map(|addition| addition.intent).collect::<Vec<_>>(), expected);
    assert!(diff.removed.is_empty());
    assert_eq!(diff.rejected.len(), 2);
    for ((rejected, (obstacle_id, obstacle)), i) in diff.rejected.iter().zip(&obstacles).zip([1, 7]) {
        assert_eq!(rejected.intent, intents[i].into());
        let Refusal::Rule(reason) = &rejected.reason else { panic!("expected rule refusal") };
        assert_eq!(
            (reason.rule, reason.other_object.as_str(), reason.required_nm),
            (Rule::CopperClearance, obstacle_id.to_string().as_str(), 35_000)
        );
        assert!((reason.actual_nm - 32_000.).abs() < 0.000_001);
        let via = board.vias().iter().find(|via| Some(via.id) == rejected.intent.record.via).unwrap();
        let track = board.tracks().iter().find(|track| track.id == rejected.intent.record.track).unwrap();
        assert!(Contour::capsule(via.at, via.at, 250_000.).gap(obstacle) >= 35_000.);
        assert!(Contour::segment(track.start, track.end, track.width_nm).unwrap().gap(obstacle) >= 35_000.);
    }
    assert_eq!(session.revision(), revision);
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before);
}

/// Exercise the shared command against real contours and authored board rules, then undo,
/// redo, save, reopen and remove. The 35 µm threshold is a fixture rule, not a fabrication standard.
#[test]
fn command_adds_eight_reports_two_and_round_trips_intent() {
    use crate::{
        ADD_DRAWING, CommandError, SET_RULES,
        board::{
            rules::Values,
            setup::LayerPurpose,
            teardrop::{EDIT_TEARDROPS, Record},
        },
        persistence::decode_documents,
    };

    let (mut session, intents, obstacles) = fixture(10, true);
    let target = view(&session).target;
    let outline = view(&session).layers().into_iter().find(|layer| layer.purpose == LayerPurpose::Outline).unwrap().id;
    let corners = [(-5_000_000, -5_000_000), (25_000_000, -5_000_000), (25_000_000, 45_000_000), (-5_000_000, 45_000_000)]
        .map(|(x_nm, y_nm)| Point { x_nm, y_nm });
    session
        .apply(ADD_DRAWING, &json!({"board":target.board,"layer":outline,"points":corners,"closed":true,"expected_revision":session.revision()}))
        .unwrap();
    let values = Values { clearance_nm: 35_000, ..Values::default() };
    session.apply(SET_RULES, &json!({"board":target.board,"rules":values,"expected_revision":session.revision()})).unwrap();
    let before = session.snapshot().unwrap();
    let before_docs = encode_documents(before.clone()).unwrap();
    let revision = session.revision();
    let add: Vec<_> = intents.iter().rev().copied().map(Record::from).collect();
    let mut params = json!({"board":target.board,"expected_revision":revision,"edits":{"add":add,"remove":[]},"dry_run":true});
    let preview = session.execute(EDIT_TEARDROPS, &params).unwrap();
    assert!(std::sync::Arc::ptr_eq(&before, &session.snapshot().unwrap()));
    assert_eq!(session.revision(), revision);
    params["dry_run"] = json!(false);
    let applied = session.execute(EDIT_TEARDROPS, &params).unwrap();
    let diff = &applied["teardrops"];
    let expected: Vec<_> = intents.iter().copied().enumerate().filter(|(i, _)| *i != 1 && *i != 7).map(|(_, intent)| Record::from(intent)).collect();
    assert_eq!(diff["added"], json!(expected));
    assert_eq!(diff["copper"].as_array().unwrap().len(), 8);
    assert_eq!(diff["rejected"].as_array().unwrap().len(), 2);
    for (report, ((obstacle, _), i)) in diff["rejected"].as_array().unwrap().iter().zip(obstacles.iter().zip([1, 7])) {
        assert_eq!(report["intent"], json!(Record::from(intents[i])));
        assert_eq!(report["reason"]["kind"], "rule");
        let reason = &report["reason"]["detail"];
        assert_eq!(reason["rule"], "copper_clearance");
        assert_eq!(reason["other_object"], obstacle.to_string());
        assert_eq!(reason["required_nm"], 35_000);
        assert!((reason["actual_nm"].as_f64().unwrap() - 32_000.).abs() < 0.000_001);
    }
    for key in ["added", "removed", "copper", "rejected"] {
        assert_eq!(preview["teardrops"][key], diff[key]);
    }
    assert_eq!(view(&session).teardrops(), expected.as_slice());
    let applied_revision = session.revision();
    assert!(matches!(session.execute(EDIT_TEARDROPS, &params), Err(CommandError::StaleRevision { current }) if current == applied_revision));
    let blocked_only = json!({"board":target.board,"expected_revision":applied_revision,"edits":{"add":[Record::from(intents[1])],"remove":[]}});
    let current = session.snapshot().unwrap();
    assert_eq!(session.execute(EDIT_TEARDROPS, &blocked_only).unwrap()["teardrops"]["rejected"], json!([diff["rejected"][0]]));
    assert!(std::sync::Arc::ptr_eq(&current, &session.snapshot().unwrap()));
    assert_eq!(session.revision(), applied_revision);
    let path = current.board_document_path().unwrap();
    // Stage a missing setup only in a private copy to exercise the native writer's guard.
    let mut missing_setup = current.as_ref().clone();
    std::sync::Arc::make_mut(&mut missing_setup.board).setup = None;
    assert!(matches!(encode_documents(std::sync::Arc::new(missing_setup)), Err(error) if error.contains("teardrops require a copper board setup")));
    let saved = encode_documents(current).unwrap();
    let mut board_json: serde_json::Value = serde_json::from_slice(saved.get(&path).unwrap()).unwrap();
    assert_eq!(board_json["format"], crate::persistence::CURRENT_BOARD_FORMAT);
    assert_eq!(board_json["teardrops"], json!(expected));
    let mut without_setup = saved.clone();
    let mut unconfigured = board_json.clone();
    assert!(unconfigured.as_object_mut().unwrap().remove("setup").is_some());
    without_setup.insert(path.clone(), serde_json::to_vec(&unconfigured).unwrap());
    assert!(decode_documents(&without_setup).is_err());
    let mut wrong_version = saved.clone();
    board_json["format"] = json!("pcbcraft-board/19");
    wrong_version.insert(path, serde_json::to_vec(&board_json).unwrap());
    assert!(matches!(decode_documents(&wrong_version), Err(error) if error.contains("teardrops require board format 37 or 41")));
    assert_eq!(view(&session).require_linear_copper().unwrap_err(), crate::board::teardrop::UNSUPPORTED);
    let groups = view(&session).setup().unwrap().layer_groups();
    assert_eq!(
        session.execute(crate::INSPECT_LAYER_GROUPS, &json!({"board":target.board})).unwrap(),
        json!({"revision":applied_revision,"layer_groups":groups})
    );
    let findings = view(&session).orientation_findings();
    assert_eq!(
        session.execute(crate::CHECK_ASSEMBLY, &json!({"board":target.board})).unwrap(),
        json!({"revision":applied_revision,"assembly_check":{"board":target,"findings":findings}})
    );
    assert_eq!(session.apply(crate::CHECK_ASSEMBLY, &json!({"board":target.board})).unwrap(), applied_revision);
    assert_eq!(
        session.execute(crate::CHECK_ASSEMBLY, &json!({"board":uuid::Uuid::from_u128(9)})).unwrap_err().code(),
        crate::error_codes::ErrorCode::NotFound
    );
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), saved);
    session.execute("edit.undo", &serde_json::Value::Null).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before_docs);
    session.execute("edit.redo", &serde_json::Value::Null).unwrap();
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), saved);
    session.open_snapshot(decode_documents(&saved).unwrap());
    assert_eq!(view(&session).teardrops(), expected.as_slice());
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), saved);
    let remove: Vec<_> = expected.iter().map(|record| record.id).collect();
    let removed = session
        .execute(EDIT_TEARDROPS, &json!({"board":target.board,"expected_revision":session.revision(),"edits":{"add":[],"remove":remove}}))
        .unwrap();
    assert_eq!(removed["teardrops"]["removed"], json!(expected));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before_docs);
}

/// Multiple outline paths must identify the actual crossing, spacing or enclosure drawing.
#[test]
fn command_reports_the_blocking_outline_drawing() {
    use crate::{
        ADD_DRAWING, SET_RULES,
        board::{
            rules::Values,
            setup::LayerPurpose,
            teardrop::{EDIT_TEARDROPS, Record},
        },
    };

    let (mut session, intents, _) = fixture(3, false);
    let target = view(&session).target;
    let layer = view(&session).layers().into_iter().find(|layer| layer.purpose == LayerPurpose::Outline).unwrap().id;
    let path = |session: &mut Session, coordinates: &[(i64, i64)], closed| {
        let points: Vec<_> = coordinates.iter().map(|&(x_nm, y_nm)| Point { x_nm, y_nm }).collect();
        session
            .apply(ADD_DRAWING, &json!({"board":target.board,"layer":layer,"points":points,"closed":closed,"expected_revision":session.revision()}))
            .unwrap();
        view(session).drawings().iter().find(|drawing| drawing.points == points).unwrap().id
    };
    let bottom = 23_500_000;
    let perimeter = path(&mut session, &[(-5_000_000, -5_000_000), (25_000_000, -5_000_000), (25_000_000, bottom), (-5_000_000, bottom)], true);
    let spacing = path(&mut session, &[(260_000, 19_780_000), (260_000, 19_730_000)], false);
    let crossing = path(&mut session, &[(260_000, 21_780_000), (260_000, 21_925_000)], false);
    // This closer open path cannot be the enclosing reference for the last attachment.
    path(&mut session, &[(260_000, 23_780_000), (260_000, 23_925_000)], false);
    let add: Vec<_> = intents.iter().copied().map(Record::from).collect();
    let outside = intents[2].derive(view(&session)).unwrap();
    let outside_gap = (outside.vertices.iter().map(|point| point.y_nm).min().unwrap() - bottom) as f64;
    let run = |session: &mut Session, edge_clearance_nm| {
        let rules = Values { edge_clearance_nm, ..Values::default() };
        session.apply(SET_RULES, &json!({"board":target.board,"rules":rules,"expected_revision":session.revision()})).unwrap();
        session
            .execute(
                EDIT_TEARDROPS,
                &json!({"board":target.board,"expected_revision":session.revision(),"edits":{"add":add,"remove":[]},"dry_run":true}),
            )
            .unwrap()
    };
    let report = run(&mut session, 100_000);
    let rejected = report["teardrops"]["rejected"].as_array().unwrap();
    assert_eq!(rejected.len(), 3);
    for (item, (intent, drawing, rule, gap)) in rejected.iter().zip([
        (add[0], spacing, "board_edge_clearance", 82_000.),
        (add[1], crossing, "board_edge_crossing", 0.),
        (add[2], perimeter, "outside_board_outline", outside_gap),
    ]) {
        assert_eq!(item["intent"], json!(intent));
        assert_eq!(item["reason"]["kind"], "rule");
        let reason = &item["reason"]["detail"];
        assert_eq!(reason["rule"], rule);
        assert_eq!(reason["other_object"], drawing.to_string());
        assert_eq!(reason["required_nm"], 100_000);
        assert!((reason["actual_nm"].as_f64().unwrap() - gap).abs() < 0.000_001);
    }
    let zero = run(&mut session, 0);
    assert_eq!(zero["teardrops"]["added"], json!([add[0]]));
    let still_crosses = &zero["teardrops"]["rejected"][0]["reason"]["detail"];
    assert_eq!(still_crosses, &json!({"rule":"board_edge_crossing","other_object":crossing,"required_nm":0,"actual_nm":0.}));
}

/// A teardrop whose copper would lie inside a board cut-out is refused as off the board and
/// names the cut-out drawing, not the outer outline; a via on solid board still gets its teardrop.
#[test]
fn command_refuses_a_teardrop_inside_a_board_cut_out() {
    use crate::board::{
        drc::tests::outline_square,
        teardrop::{EDIT_TEARDROPS, Record},
    };

    // Vias at (0, 20) mm and (0, 22) mm; the 3 mm cut-out holds only the first via's site.
    let (mut session, intents, _) = fixture(2, false);
    let target = view(&session).target;
    outline_square(&mut session, -5, -5, 50);
    let cut_out = outline_square(&mut session, -2, 18, 3);
    let add: Vec<_> = intents.iter().copied().map(Record::from).collect();
    let revision = session.revision();
    let report = session
        .execute(EDIT_TEARDROPS, &json!({"board":target.board,"expected_revision":revision,"edits":{"add":add,"remove":[]},"dry_run":true}))
        .unwrap();
    assert_eq!(session.revision(), revision);
    assert_eq!(report["teardrops"]["added"], json!([add[1]]), "{report:#}");
    let rejected = report["teardrops"]["rejected"].as_array().unwrap();
    assert_eq!(rejected.len(), 1, "{report:#}");
    assert_eq!(rejected[0]["intent"], json!(add[0]));
    let reason = &rejected[0]["reason"]["detail"];
    assert_eq!(reason["rule"], "outside_board_outline");
    assert_eq!(reason["other_object"], cut_out.to_string());
    assert!(reason["actual_nm"].as_f64().unwrap() > 0., "{reason}");
}

/// A malformed second report fails the batch even after the first addition was accepted.
#[test]
fn refuses_malformed_rule_reports_without_returning_a_partial_plan() {
    let (session, intents, _) = fixture(2, false);
    let [first, second] = intents.as_slice() else { panic!("fixture intents") };
    let board = view(&session);
    let edits = [Edit::Add((*second).into()), Edit::Add((*first).into())];
    let clearance = RuleBlock { rule: Rule::CopperClearance, other_object: first.track.to_string(), required_nm: 35_000, actual_nm: 34_999. };
    let contact = RuleBlock { rule: Rule::ConflictingContact, required_nm: 0, actual_nm: 0., ..clearance.clone() };
    let evaluate = |report: RuleBlock| {
        plan(board, &[], &edits, |candidate, _, accepted| {
            if candidate.intent == (*second).into() {
                assert_eq!(accepted.len(), 1);
                assert_eq!(accepted[0].intent, (*first).into());
                Ok::<_, ()>(Some(report.clone()))
            } else {
                Ok(None)
            }
        })
    };
    let edge_spacing = RuleBlock { rule: Rule::BoardEdgeClearance, other_object: "board-outline".into(), ..clearance.clone() };
    let edge_crossing = RuleBlock { rule: Rule::BoardEdgeCrossing, required_nm: 0, actual_nm: 0., ..edge_spacing.clone() };
    let outside = RuleBlock { rule: Rule::OutsideBoardOutline, actual_nm: 40_000., ..edge_spacing.clone() };
    for valid in
        [clearance.clone(), contact.clone(), RuleBlock { actual_nm: -1., ..contact.clone() }, edge_spacing.clone(), edge_crossing.clone(), outside]
    {
        let diff = evaluate(valid.clone()).unwrap();
        assert_eq!(diff.rejected, vec![Rejected { intent: (*second).into(), reason: Refusal::Rule(valid) }]);
    }
    for invalid in [
        RuleBlock { actual_nm: 35_000., ..clearance.clone() },
        RuleBlock { actual_nm: 35_000., ..edge_spacing.clone() },
        RuleBlock { actual_nm: 40_000., ..edge_spacing.clone() },
        RuleBlock { actual_nm: 0., required_nm: 0, ..edge_spacing.clone() },
        RuleBlock { actual_nm: -1., ..edge_spacing },
        RuleBlock { actual_nm: 1., ..edge_crossing },
        RuleBlock { actual_nm: f64::NAN, ..clearance.clone() },
        RuleBlock { actual_nm: f64::NEG_INFINITY, ..contact.clone() },
        RuleBlock { required_nm: -1, ..contact.clone() },
        RuleBlock { other_object: " ".into(), ..contact.clone() },
        RuleBlock { actual_nm: 1., ..contact },
    ] {
        assert_eq!(evaluate(invalid), Err(Error::InvalidRuleReport(second.id)));
    }
}

/// A requested removal is included in the diff and absent from the evaluator's retained set.
#[test]
fn removes_without_requiring_geometry_and_reports_a_bad_new_site() {
    let (session, intents, _) = fixture(4, false);
    let [remove, keep, add, ..] = intents[..] else { panic!("fixture intents") };
    let bad = ViaTeardrop { track: Uuid::from_u128(100), ..intents[3] };
    let diff = plan(
        view(&session),
        &[keep.into(), remove.into()],
        &[Edit::Add(bad.into()), Edit::Add(add.into()), Edit::Remove(remove.id)],
        |candidate, retained, accepted| {
            assert_eq!(candidate.intent, add.into());
            assert_eq!(retained, &[keep.into()]);
            assert!(accepted.is_empty());
            Ok::<_, ()>(None)
        },
    )
    .unwrap();
    assert_eq!(diff.removed, vec![remove.into()]);
    assert_eq!(diff.added[0].intent, add.into());
    assert_eq!(diff.rejected, vec![Rejected { intent: bad.into(), reason: Refusal::Shape(ShapeError::MissingTrack) }]);
}

/// Invalid batches never reach rule evaluation, and incomplete evaluation yields no partial diff.
#[test]
fn rejects_bad_batches_and_fails_closed_if_rules_are_unavailable() {
    let (session, intents, _) = fixture(2, false);
    let board = view(&session);
    let [a, b, ..] = intents[..] else { panic!("fixture intents") };
    let unavailable = |_: &Addition, _: &[Intent], _: &[Addition]| -> Result<Option<RuleBlock>, ()> { panic!("rule call before preflight") };
    let same_site = ViaTeardrop { id: b.id, ..a };
    let foreign = ViaTeardrop { board: BoardTarget { board: Uuid::nil(), ..board.target }, ..a };
    let add = |via: ViaTeardrop| Edit::Add(via.into());
    assert_eq!(plan(board, &[a.into()], &[], unavailable), Ok(Plan { board: board.target, added: vec![], removed: vec![], rejected: vec![] }));
    assert_eq!(plan(board, &vec![a.into(); MAX_INTENTS + 1], &[], unavailable), Err(Error::TooManyIntents));
    for (edits, error) in [
        ([add(a), add(a)], Error::DuplicateId(a.id)),
        ([add(a), add(same_site)], Error::DuplicateSite(Site::Via(a.via, a.track))),
        ([add(a), add(foreign)], Error::WrongBoard(a.id)),
        ([add(a), Edit::Remove(b.id)], Error::MissingRemoval(b.id)),
    ] {
        assert_eq!(plan(board, &[], &edits, unavailable), Err(error));
    }
    assert_eq!(
        plan(board, &[], &[add(b), add(a)], |candidate, _, accepted| {
            if candidate.intent == a.into() {
                Ok(None)
            } else {
                assert_eq!(accepted[0].intent, a.into());
                Err("policy unavailable")
            }
        }),
        Err(Error::RuleEvaluation { id: b.id, cause: "policy unavailable" }),
    );
}

/// Planning enforces the board-wide junction cap across retained intents plus one new addition.
#[test]
fn plan_enforces_board_wide_junction_cap() {
    use crate::board::teardrop::Record;

    let session = routed_fixture();
    let board = view(&session);
    let host = Uuid::from_u128(10_000);
    let parameters = Parameters { length: Length::Percent(20), max_length_nm: None, width_pct: 80, max_width_nm: None };
    let junction = |index: u128| {
        Record {
            id: Uuid::from_u128(index),
            via: None,
            host_track: Some(host),
            width_change: None,
            track: Uuid::from_u128(20_000 + index),
            parameters,
        }
        .on(board.target)
    };
    let retained: Vec<_> = (1..=MAX_JUNCTIONS as u128).map(junction).collect();
    let extra = junction(MAX_JUNCTIONS as u128 + 1);
    let unavailable = |_: &Addition, _: &[Intent], _: &[Addition]| -> Result<Option<RuleBlock>, ()> { panic!("rule call before preflight") };
    assert_eq!(plan(board, &retained, &[Edit::Add(extra)], unavailable), Err(Error::TooManyIntents));
}

/// Command schema and runtime agree on integer-valued JSON numbers (accepting `100.0`, refusing
/// `100.5`) and on the combined 8,192-intent limit across `add` and `add_junctions`.
#[test]
fn schema_and_runtime_align_on_integer_numbers_and_combined_limit() {
    use crate::board::{
        drc::tests::outline_square,
        teardrop::{EDIT_TEARDROPS, command},
    };
    use crate::persistence::encode_documents;

    // Schema publishes exact combined-limit clauses for add_junctions counts 1..=128.
    let schema = command::schema();
    assert_eq!(schema["if"]["required"], json!(["add_junctions"]));
    let all_of = schema["then"]["allOf"].as_array().expect("combined limit allOf");
    assert_eq!(all_of.len(), MAX_JUNCTIONS);
    assert_eq!(all_of[0]["if"]["properties"]["add_junctions"]["minItems"], json!(1));
    assert_eq!(all_of[0]["then"]["properties"]["add"]["maxItems"], json!(MAX_INTENTS - 1));
    assert_eq!(all_of[MAX_JUNCTIONS - 1]["if"]["properties"]["add_junctions"]["minItems"], json!(MAX_JUNCTIONS));
    assert_eq!(all_of[MAX_JUNCTIONS - 1]["then"]["properties"]["add"]["maxItems"], json!(MAX_INTENTS - MAX_JUNCTIONS));

    // Fixture with a valid via site and a valid perpendicular T-junction site.
    let (mut session, intents, _) = fixture(1, false);
    let target = view(&session).target;
    let layer = copper_layers(&session)[0];
    outline_square(&mut session, -5, -5, 50);
    session
        .apply(
            ADD_TRACKS,
            &json!({"layer":layer,"width_nm":500_000,"points":[{"x_nm":20_000_000,"y_nm":20_000_000},{"x_nm":26_000_000,"y_nm":20_000_000}],
                "expected_revision":session.revision()}),
        )
        .unwrap();
    let host = view(&session).tracks().iter().find(|t| t.start.x_nm == 20_000_000).unwrap().id;
    session
        .apply(
            ADD_TRACKS,
            &json!({"layer":layer,"width_nm":250_000,"points":[{"x_nm":23_000_000,"y_nm":20_000_000},{"x_nm":23_000_000,"y_nm":23_000_000}],
                "expected_revision":session.revision()}),
        )
        .unwrap();
    let stem = view(&session).tracks().iter().find(|t| t.start.x_nm == 23_000_000 && t.end.y_nm == 23_000_000).unwrap().id;
    let via_intent = intents[0];
    let junction_id = Uuid::from_u128(0x7ea2_0001);

    let int_params = |rev| {
        json!({
            "board": target.board,
            "expected_revision": rev,
            "edits": {
                "add": [{
                    "id": via_intent.id,
                    "via": via_intent.via,
                    "track": via_intent.track,
                    "parameters": {"length": {"percent": 20}, "width_pct": 80, "max_length_nm": 500_000, "max_width_nm": 600_000}
                }],
                "add_junctions": [{
                    "id": junction_id,
                    "host_track": host,
                    "track": stem,
                    "parameters": {"length": {"percent": 100}, "width_pct": 160, "max_length_nm": 600_000, "max_width_nm": 900_000}
                }],
                "remove": []
            }
        })
    };
    let float_int_params = |rev| {
        json!({
            "board": target.board,
            "expected_revision": rev,
            "edits": {
                "add": [{
                    "id": via_intent.id,
                    "via": via_intent.via,
                    "track": via_intent.track,
                    "parameters": {"length": {"percent": 20.0}, "width_pct": 80.0, "max_length_nm": 500_000.0, "max_width_nm": 600_000.0}
                }],
                "add_junctions": [{
                    "id": junction_id,
                    "host_track": host,
                    "track": stem,
                    "parameters": {"length": {"percent": 100.0}, "width_pct": 160.0, "max_length_nm": 600_000.0, "max_width_nm": 900_000.0}
                }],
                "remove": []
            }
        })
    };

    // Integer-valued floats pass both validate_project_command and execute, producing identical bytes.
    let mut clone = Session::default();
    clone.open_snapshot(session.snapshot().unwrap());
    let rev = session.revision();
    let float_req = float_int_params(rev);
    assert!(session.validate_project_command(EDIT_TEARDROPS, &float_req).is_ok());
    let float_report = session.execute(EDIT_TEARDROPS, &float_req).unwrap();
    let int_report = clone.execute(EDIT_TEARDROPS, &int_params(clone.revision())).unwrap();
    assert_eq!(float_report["teardrops"], int_report["teardrops"]);
    assert_eq!(float_report["teardrops"]["added"].as_array().unwrap().len(), 2);
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), encode_documents(clone.snapshot().unwrap()).unwrap());

    // Fractional floats are rejected by both validator and runtime without altering state.
    let before_refusal = session.snapshot().unwrap();
    let rev_before_refusal = session.revision();
    let hist_before_refusal = (session.undo.len(), session.redo.len());
    let fractional = json!({
        "board": target.board,
        "expected_revision": rev_before_refusal,
        "edits": {
            "add": [],
            "add_junctions": [{
                "id": Uuid::from_u128(0x7ea2_0002),
                "host_track": host,
                "track": stem,
                "parameters": {"length": {"percent": 100.5}, "width_pct": 160}
            }],
            "remove": []
        }
    });
    assert!(matches!(session.validate_project_command(EDIT_TEARDROPS, &fractional), Err(CommandError::InvalidParams(_))));
    assert!(matches!(session.execute(EDIT_TEARDROPS, &fractional), Err(CommandError::InvalidParams(_))));
    assert!(std::sync::Arc::ptr_eq(&before_refusal, &session.snapshot().unwrap()));
    assert_eq!(session.revision(), rev_before_refusal);
    assert_eq!((session.undo.len(), session.redo.len()), hist_before_refusal);

    // Combined 8192 + 1 exceeds the cap at admission (both validator and execute) without altering state.
    let dummy_via = json!({"id": Uuid::from_u128(1), "via": via_intent.via, "track": via_intent.track,
        "parameters": {"length": {"percent": 20}, "width_pct": 80}});
    let dummy_junction = json!({"id": Uuid::from_u128(2), "host_track": host, "track": stem,
        "parameters": {"length": {"percent": 100}, "width_pct": 160}});
    let over_combined = json!({
        "board": target.board,
        "expected_revision": rev_before_refusal,
        "edits": {"add": vec![dummy_via; MAX_INTENTS], "add_junctions": [dummy_junction], "remove": []}
    });
    assert!(matches!(session.validate_project_command(EDIT_TEARDROPS, &over_combined), Err(CommandError::InvalidParams(_))));
    assert!(matches!(session.execute(EDIT_TEARDROPS, &over_combined), Err(CommandError::InvalidParams(_))));
    assert!(std::sync::Arc::ptr_eq(&before_refusal, &session.snapshot().unwrap()));
    assert_eq!(session.revision(), rev_before_refusal);
    assert_eq!((session.undo.len(), session.redo.len()), hist_before_refusal);
}

/// Overlay `added` obstacles use a per-layer spatial index and match an exhaustive linear oracle
/// across additions, removals, and re-adding the same UUID at a new location.
#[test]
fn overlay_indexed_added_matches_linear_oracle_with_removals_and_readds() {
    use crate::board::geometry::Contour;

    let (session, _, _) = fixture(1, false);
    let target = view(&session).target;
    let [front, back] = [copper_layers(&session)[0], copper_layers(&session)[1]];
    let query = session.clearance_query_with_rules(target, &json!({})).unwrap();
    let mut overlay = query.overlay();
    let mut active = std::collections::BTreeMap::<Uuid, (Contour, Vec<Uuid>)>::new();
    let capsule = |x, y, r| {
        let p = Point { x_nm: x, y_nm: y };
        Contour::capsule(p, p, r)
    };
    for i in 0..512u128 {
        let id = Uuid::from_u128(0x9000 + i);
        let x = ((i % 32) as i64) * 2_000_000;
        let y = ((i / 32) as i64) * 2_000_000;
        let layers = if i % 3 == 0 { vec![front, back] } else if i % 3 == 1 { vec![back] } else { vec![front] };
        let contour = capsule(x, y, 200_000.);
        overlay.add(id, contour.clone(), layers.clone(), None).unwrap();
        active.insert(id, (contour, layers));
    }
    // Remove every 7th obstacle and re-add one removed ID at a new position.
    for i in (0..512u128).step_by(7) {
        let id = Uuid::from_u128(0x9000 + i);
        overlay.remove_added(id).unwrap();
        active.remove(&id);
    }
    let readded_id = Uuid::from_u128(0x9000);
    let readded_contour = capsule(5_000_000, 5_000_000, 250_000.);
    overlay.add(readded_id, readded_contour.clone(), vec![front], None).unwrap();
    active.insert(readded_id, (readded_contour, vec![front]));

    let margin = query.authority().clearance_nm() as f64;
    for (x, y, layers) in [
        (0, 0, vec![front]),
        (5_000_000, 5_000_000, vec![front]),
        (10_000_000, 6_000_000, vec![back]),
        (14_000_000, 8_000_000, vec![front, back]),
    ] {
        let probe = capsule(x, y, 100_000.);
        let [pa, pb, pc, pd] = probe.bounds();
        let actual: Vec<Uuid> = overlay
            .candidates(&probe, &layers)
            .unwrap()
            .into_iter()
            .filter_map(|id| match id {
                crate::board::clearance::ObstacleId::Added(uuid) => Some(uuid),
                crate::board::clearance::ObstacleId::Source(_) => None,
            })
            .collect();
        let expected: Vec<Uuid> = active
            .iter()
            .filter_map(|(&id, (contour, item_layers))| {
                let [ia, ib, ic, idy] = contour.bounds();
                let shares = layers.iter().any(|l| item_layers.contains(l));
                let near = pa <= ic + margin && ia <= pc + margin && pb <= idy + margin && ib <= pd + margin;
                (shares && near).then_some(id)
            })
            .collect();
        assert_eq!(actual, expected);
    }
}

/// Near-cap `pcb.edit_teardrops` (8,064 retained via intents + 128 new T-junctions = 8,192 total)
/// runs via resumable copper preparation without synchronous geometry, cancels cleanly mid-flight,
/// and uses indexed spatial pruning rather than an O(N^2) scan over retained/added intents.
#[test]
fn prepared_teardrop_edit_scales_with_spatial_index_and_cancels_cleanly() {
    use crate::board::{
        drc::tests::outline_square,
        teardrop::{EDIT_TEARDROPS, Record, planner::take_edit_work},
        track::{Track, Via},
    };
    use crate::persistence::encode_documents;
    use std::sync::Arc;
    use std::time::Instant;

    let mut session = routed_fixture();
    let layer = copper_layers(&session)[0];
    outline_square(&mut session, -10, -10, 400);
    let mut project = session.project().unwrap().clone();
    let board = Arc::make_mut(&mut project.board);
    board.tracks.clear();
    board.vias.clear();
    board.teardrops.clear();

    // 8,064 spaced via + stem pairs with retained via teardrop intents on a 90x90 grid (3 mm pitch).
    let retained_count = MAX_INTENTS - MAX_JUNCTIONS; // 8,064
    let via_params = Parameters { length: Length::Percent(20), max_length_nm: None, width_pct: 80, max_width_nm: None };
    for i in 0..retained_count {
        let x = 2_000_000 + (i as i64 % 90) * 3_000_000;
        let y = 2_000_000 + (i as i64 / 90) * 3_000_000;
        let via_id = Uuid::from_u128(0x10_0000 + i as u128);
        let track_id = Uuid::from_u128(0x20_0000 + i as u128);
        let td_id = Uuid::from_u128(0x30_0000 + i as u128);
        board.vias.push(Via {
            id: via_id,
            locked: false,
            at: Point { x_nm: x, y_nm: y },
            diameter_nm: 500_000,
            drill_nm: 300_000,
            net_assignment: None,
            protection: None,
            test_points: Default::default(),
        });
        board.tracks.push(Track {
            id: track_id,
            locked: false,
            layer,
            width_nm: 100_000,
            start: Point { x_nm: x, y_nm: y },
            end: Point { x_nm: x + 800_000, y_nm: y },
        });
        board.teardrops.push(Record { id: td_id, via: Some(via_id), host_track: None, width_change: None, track: track_id, parameters: via_params });
    }

    // 128 spaced perpendicular T-junctions in a separate band below the via grid.
    let junction_params = Parameters { length: Length::Percent(100), max_length_nm: None, width_pct: 160, max_width_nm: None };
    let mut junction_records = Vec::with_capacity(MAX_JUNCTIONS);
    for j in 0..MAX_JUNCTIONS {
        let x = 2_000_000 + (j as i64 % 32) * 10_000_000;
        let y = 300_000_000 + (j as i64 / 32) * 10_000_000;
        let host_id = Uuid::from_u128(0x40_0000 + j as u128);
        let stem_id = Uuid::from_u128(0x50_0000 + j as u128);
        let td_id = Uuid::from_u128(0x60_0000 + j as u128);
        board.tracks.push(Track {
            id: host_id,
            locked: false,
            layer,
            width_nm: 500_000,
            start: Point { x_nm: x, y_nm: y },
            end: Point { x_nm: x + 6_000_000, y_nm: y },
        });
        board.tracks.push(Track {
            id: stem_id,
            locked: false,
            layer,
            width_nm: 250_000,
            start: Point { x_nm: x + 3_000_000, y_nm: y },
            end: Point { x_nm: x + 3_000_000, y_nm: y + 3_000_000 },
        });
        junction_records.push(Record {
            id: td_id,
            via: None,
            host_track: Some(host_id),
            width_change: None,
            track: stem_id,
            parameters: junction_params,
        });
    }
    board.vias.sort_by_key(|v| v.id);
    board.tracks.sort_by_key(|t| t.id);
    board.teardrops.sort_by_key(|r| r.id);

    session.open_snapshot(Arc::new(project));
    let target = view(&session).target;
    let before = session.snapshot().unwrap();
    let before_rev = session.revision();
    let before_history = (session.undo.len(), session.redo.len());
    let before_bytes = encode_documents(before.clone()).unwrap();

    // Representative 16-junction dry-run timing.
    let rep_params = json!({
        "board": target.board,
        "expected_revision": before_rev,
        "dry_run": true,
        "edits": {"add": [], "add_junctions": &junction_records[..16], "remove": []}
    });
    let t_rep = Instant::now();
    crate::board::clearance::FORBID_SYNCHRONOUS_GEOMETRY.set(true);
    let mut rep_job = session.prepare_copper_edit(EDIT_TEARDROPS, &rep_params).unwrap();
    while !rep_job.step(128) {}
    let rep_prepared = rep_job.take_result().unwrap().unwrap();
    assert!(!rep_prepared.is_effectful());
    let (_, rep_report) = session.commit_copper_edit_with_report(rep_prepared).unwrap();
    let rep_ms = t_rep.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(rep_report.unwrap()["teardrops"]["added"].as_array().unwrap().len(), 16);

    // Near-cap 128-junction addition over 8,064 retained vias (= 8,192 total intents).
    let cap_params = json!({
        "board": target.board,
        "expected_revision": before_rev,
        "dry_run": false,
        "edits": {"add": [], "add_junctions": junction_records, "remove": []}
    });

    // Cancellation mid-flight leaves snapshot, revision, undo/redo and saved bytes untouched.
    let mut canceled = session.prepare_copper_edit(EDIT_TEARDROPS, &cap_params).unwrap();
    assert!(!canceled.step(16));
    assert!(!canceled.step(16));
    assert!(canceled.take_result().unwrap().is_none());
    drop(canceled);
    assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
    assert_eq!(session.revision(), before_rev);
    assert_eq!((session.undo.len(), session.redo.len()), before_history);
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), before_bytes);

    // Full near-cap preparation + commit with synchronous geometry forbidden.
    let _ = take_edit_work();
    let t_cap = Instant::now();
    let mut job = session.prepare_copper_edit(EDIT_TEARDROPS, &cap_params).unwrap();
    let admit_ms = t_cap.elapsed().as_secs_f64() * 1_000.0;
    let mut steps = 0usize;
    while !job.step(128) {
        steps += 1;
        assert!(steps < 10_000, "teardrop preparation did not finish in bounded steps");
    }
    let prepared = job.take_result().unwrap().unwrap();
    assert!(prepared.is_effectful());
    let t_commit = Instant::now();
    let (new_rev, report) = session.commit_copper_edit_with_report(prepared).unwrap();
    let commit_ms = t_commit.elapsed().as_secs_f64() * 1_000.0;
    let total_ms = t_cap.elapsed().as_secs_f64() * 1_000.0;
    crate::board::clearance::FORBID_SYNCHRONOUS_GEOMETRY.set(false);

    let work = take_edit_work();
    assert_eq!(work.accepted, MAX_JUNCTIONS);
    assert_eq!(work.rejected, 0);
    // An O(N^2) linear scan over 8,064 retained + 128 new intents visits 1,040,320 overlay bounds.
    // The per-layer R*-tree must visit far fewer nodes.
    assert!(work.visited < 150_000, "spatial pruning regressed: visited={} work={work:?}", work.visited);
    assert_eq!(new_rev, before_rev + 1);
    assert_eq!(report.unwrap()["teardrops"]["added"].as_array().unwrap().len(), MAX_JUNCTIONS);
    assert_eq!(view(&session).teardrops().len(), MAX_INTENTS);

    // Single undo step restores the exact pre-edit snapshot.
    session.execute("edit.undo", &Value::Null).unwrap();
    assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
    assert_eq!(view(&session).teardrops().len(), retained_count);

    eprintln!(
        "TEARDROP-BENCH rep_16_ms={rep_ms:.2} cap_admit_ms={admit_ms:.2} cap_commit_ms={commit_ms:.2} cap_8192_total_ms={total_ms:.2} visited={} indexed={} steps={steps}",
        work.visited, work.indexed
    );
}
