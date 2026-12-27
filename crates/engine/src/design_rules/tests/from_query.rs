use super::*;
use crate::{
    board::{
        local_nets::{LocalNets, Row},
        track::tests::{copper_layers, view},
    },
    query::{MAX_QUERY_BYTES, ParseErrorKind},
};
use ScopeRefusalKind::{AmbiguousValue, Syntax, UnknownBoard, UnknownValue, Unsupported};

/// Ask the shared read command for a scope, as GUI and agents do.
fn translate(session: &mut Session, text: &str) -> Result<Value, CommandError> {
    let board = board_id(session);
    session.execute(INSPECT, &json!({"scope_query":{"board":board,"text":text}})).map(|reply| reply["scope"].clone())
}

/// The saved identity of a net, read from registry inspection rather than the translator.
fn net_id(session: &Session, name: &str) -> Uuid {
    let registry = session.project().unwrap().inspect_net_registry().unwrap();
    let row = registry["nets"].as_array().unwrap().iter().find(|row| row["name"] == name).unwrap().clone();
    serde_json::from_value(row["id"].clone()).unwrap()
}

/// The kind and offset of a refusal, with the typed API and its message in the command agreeing.
fn refused(session: &mut Session, text: &str) -> (ScopeRefusalKind, usize) {
    let error = session.project().unwrap().scope_from_query(board_id(session), text).unwrap_err();
    assert!(error.to_string().starts_with(&format!("byte {}: ", error.offset)), "{error}");
    let command = translate(session, text).unwrap_err();
    assert!(matches!(&command, CommandError::InvalidParams(message) if *message == error.to_string()), "{text}: {command:?}");
    (error.kind, error.offset)
}

/// An accepted board with the net ACCEPTED promoted and two classes.
pub(super) fn fixture() -> (Session, Uuid, Uuid, Uuid) {
    let mut session = routed_fixture();
    let registry = session.project().unwrap().inspect_net_registry().unwrap();
    let anchor = registry["nets"].as_array().unwrap().iter().find(|row| row["name"] == "ACCEPTED").unwrap()["anchor"].clone();
    edit(&mut session, crate::nets::PROMOTE, json!({"anchor":anchor})).unwrap();
    let net = net_id(&session, "ACCEPTED");
    let power = class(&mut session, "Power");
    let high = class(&mut session, "High voltage");
    (session, net, power, high)
}

/// Create a part group through its shared command and return its identity.
fn part_group(session: &mut Session, name: &str) -> Uuid {
    edit(session, crate::part_groups::CREATE, json!({"name":name})).unwrap();
    session.project().unwrap().part_groups().groups.iter().rev().find(|group| group.name == name).unwrap().id
}

/// Each accepted query gives the listed structured scope, which `rules.create` stores unchanged
/// and the ordinary resolver then matches like any other rule.
#[test]
fn accepted_queries_give_scopes_that_rules_store_and_resolve_unchanged() {
    let (mut session, net, power, high) = fixture();
    let analog = part_group(&mut session, "Analog");
    let connectors = part_group(&mut session, "Connectors");
    let part = session.project().unwrap().part_instance_addresses().next().unwrap();
    edit(&mut session, crate::part_groups::SET_GROUPS, json!({"part_instance":part,"groups":[analog]})).unwrap();
    let board = board_id(&session);
    let front = copper_layers(&session)[0];
    let name = json!(view(&session).layers().into_iter().find(|layer| layer.id == front).unwrap().name);
    let classes = [power.min(high), power.max(high)];
    let groups = [analog.min(connectors), analog.max(connectors)];
    let cases = [
        ("true".to_owned(), json!({"boards":[board]})),
        (r#"kind = "track""#.into(), json!({"boards":[board],"object_kinds":["track"]})),
        (r#"kind = "zone" or (kind = "pad" || kind = "zone")"#.into(), json!({"boards":[board],"object_kinds":["pad","zone"]})),
        (format!("layer = {name} or layer = {name}"), json!({"boards":[board],"layer":front})),
        (r#"net_class = "High voltage" or net_class = "Power""#.into(), json!({"boards":[board],"net_classes":classes})),
        (r#"part_group = "Connectors" or part_group = "Analog""#.into(), json!({"boards":[board],"part_groups":groups})),
        (r#"kind = "pad" and part_group = "Analog""#.into(), json!({"boards":[board],"part_groups":[analog],"object_kinds":["pad"]})),
        (r#"net = "ACCEPTED" or net = "ACCEPTED""#.into(), json!({"boards":[board],"nets":[net]})),
        (
            format!(r#"(net = "ACCEPTED" and (layer = {name})) && (kind = "via" or kind = "track")"#),
            json!({"boards":[board],"nets":[net],"layer":front,"object_kinds":["track","via"]}),
        ),
    ];
    for (text, expected) in cases {
        let before = session.snapshot().unwrap();
        let revision = session.revision();
        let reply = session.execute(INSPECT, &json!({"scope_query":{"board":board,"text":text}})).unwrap();
        assert_eq!(reply, json!({"revision":revision,"scope":expected}), "{text}");
        assert_eq!(session.revision(), revision);
        assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
        let id = create(&mut session, definition("From query", "clearance_nm", reply["scope"].clone(), 200_000));
        let stored = rules(&session).into_iter().find(|rule| rule.id == id).unwrap();
        assert_eq!(json!(stored.scope), expected, "{text}");
        if expected.get("net_classes").is_none() {
            let kind = expected["object_kinds"][0].as_str().unwrap_or("track").to_owned();
            let query = json!({"resolve":{"board":board,"net":net,"part_instance":part,"layer":front,"object_kind":kind,"kind":"clearance_nm","mode":"live"}});
            assert_eq!(session.execute(INSPECT, &query).unwrap()["winner"]["id"], json!(id), "{text}");
        }
        edit(&mut session, REMOVE, json!({"rule":id})).unwrap();
    }
}

/// Every form a scope cannot express is refused at the failing part, before any name lookup.
#[test]
fn inexpressible_queries_are_refused_with_their_position() {
    let (mut session, ..) = fixture();
    let layers = view(&session).layers();
    let names: Vec<_> =
        copper_layers(&session).iter().map(|id| json!(layers.iter().find(|layer| layer.id == *id).unwrap().name).to_string()).collect();
    let two_layers = format!("layer = {} or layer = {}", names[0], names[1]);
    for (text, offset) in [
        ("false", 0),
        (r#"true and net = "missing""#, 0),
        (r#"net = "missing" or true"#, 19),
        (r#"net != "ACCEPTED""#, 0),
        (r#"kind = "track" and not net = "ACCEPTED""#, 19),
        (r#"kind = "track" or net = "ACCEPTED""#, 18),
        (r#"kind = "track" or (kind = "via" and net = "missing")"#, 18),
        (r#"kind = "track" and kind = "via""#, 19),
        (r#"part_reference = "R1""#, 0),
        (r#"footprint = "R0402""#, 0),
        (r#"property("width_nm") > 1"#, 0),
        (two_layers.as_str(), 0),
    ] {
        assert_eq!(refused(&mut session, text), (Unsupported, offset), "{text}");
    }
    assert_eq!(refused(&mut session, ""), (Syntax(ParseErrorKind::UnexpectedToken), 0));
    assert_eq!(refused(&mut session, "colour = \"red\""), (Syntax(ParseErrorKind::UnknownField), 0));

    // The implied outline has a query name but no board setup identity.
    let mut project = session.snapshot().unwrap().as_ref().clone();
    Arc::make_mut(&mut project.board).setup = None;
    let implied = project.boards().next().unwrap().layers().remove(0);
    let error = project.scope_from_query(board_id(&session), &format!("layer = {}", json!(implied.name))).unwrap_err();
    assert_eq!((error.kind, error.offset), (Unsupported, 0));
}

/// Only the setup layer can be named when the virtual outline shares its identity.
#[test]
fn a_virtual_outline_cannot_select_a_setup_layer_with_the_same_id() {
    let mut session = board_fixture();
    let board = board_id(&session);
    let edge = view(&session).layers().into_iter().find(|layer| layer.name == "Board Outline").unwrap().id;
    let mut setup = json!(view(&session).setup_draft(2).unwrap());
    let layers = setup["layers"].as_array_mut().unwrap();
    layers.retain(|layer| layer["purpose"] != "outline");
    layers.iter_mut().find(|layer| layer["name"] == "Top").unwrap()["id"] = json!(edge);
    setup["stackup"]["strata"][0]["layer"] = json!(edge);
    edit(&mut session, crate::INITIALIZE_BOARD_SETUP, json!({"copper_layers":2,"setup":setup})).unwrap();

    assert_eq!(refused(&mut session, r#"kind = "track" and layer = "Board Outline""#), (Unsupported, 19));
    assert_eq!(translate(&mut session, r#"layer = "Top""#).unwrap(), json!({"boards":[board],"layer":edge}));

    // Default initialization adopts the outline itself under that same UUID.
    session.apply("edit.undo", &json!({})).unwrap();
    edit(&mut session, crate::INITIALIZE_BOARD_SETUP, json!({"copper_layers":2})).unwrap();
    assert_eq!(translate(&mut session, r#"layer = "Board Outline""#).unwrap(), json!({"boards":[board],"layer":edge}));
}

/// One unknown or shared name refuses the whole query, even beside a branch that resolves.
#[test]
fn unknown_and_ambiguous_names_refuse_the_whole_query() {
    let (mut session, ..) = fixture();
    for (text, offset) in [
        (r#"kind = "teardrop""#, 0),
        (r#"kind = "Track""#, 0),
        (r#"layer = "missing""#, 0),
        (r#"net_class = "power""#, 0),
        (r#"net_class = "Power" or net_class = "missing""#, 23),
        (r#"part_group = "missing""#, 0),
        (r#"kind = "track" and net = "missing""#, 19),
    ] {
        assert_eq!(refused(&mut session, text), (UnknownValue, offset), "{text}");
    }
    part_group(&mut session, "Shared");
    part_group(&mut session, "Shared");
    assert_eq!(refused(&mut session, r#"part_group = "Shared""#), (AmbiguousValue, 0));

    // A board-local net has a name but no saved identity, and may collide with an accepted name.
    let mut project = session.snapshot().unwrap().as_ref().clone();
    let board = Arc::make_mut(&mut project.board);
    let rows = vec![Row::Net { id: 1, name: "LOCAL".into() }, Row::Net { id: 2, name: "ACCEPTED".into() }];
    board.local_nets = Arc::new(LocalNets::from_rows(rows, board).unwrap());
    let id = board_id(&session);
    for (text, kind) in [(r#"net = "LOCAL""#, Unsupported), (r#"net = "ACCEPTED""#, AmbiguousValue)] {
        let error = project.scope_from_query(id, text).unwrap_err();
        assert_eq!((error.kind, error.offset), (kind, 0), "{text}");
    }
}

/// A term keeps the id limit of authored scopes: 256 distinct nets fit and one more is refused.
#[test]
fn a_query_term_accepts_the_scope_id_limit_and_refuses_one_more() {
    let mut session = board_fixture();
    let root = session.project().unwrap().sheet_target().id();
    edit(&mut session, crate::hierarchy::CREATE_CHILD, json!({"name":"Extra","x_nm":0,"y_nm":25_400_000})).unwrap();
    let extra = session.project().unwrap().sheets().nth(1).unwrap().target.id();
    for index in 0..=MAX_SCOPE_IDS {
        let sheet = if index == MAX_SCOPE_IDS { extra } else { root };
        let params = json!({"sheet":sheet,"name":format!("N{index}"),"style":"global","x_nm":index as i64 * 2_540_000,"y_nm":0});
        edit(&mut session, crate::net_labels::ADD, params).unwrap();
    }
    let text = |count: usize| (0..count).map(|index| format!("net = \"N{index}\"")).collect::<Vec<_>>().join(" or ");
    let scope = translate(&mut session, &text(MAX_SCOPE_IDS)).unwrap();
    assert_eq!(scope["nets"].as_array().unwrap().len(), MAX_SCOPE_IDS);
    create(&mut session, definition("Many nets", "clearance_nm", scope, 200_000));
    let over = format!("kind = \"track\" and ({})", text(MAX_SCOPE_IDS + 1));
    assert_eq!(refused(&mut session, &over), (Unsupported, 19));
}

/// The request object is strict, bounded and separate from a resolution request.
#[test]
fn scope_queries_check_their_request_and_work_read_only() {
    let mut author = board_fixture();
    let board = board_id(&author);
    let command = crate::command(INSPECT).unwrap();
    let long = format!("true{}", " ".repeat(MAX_QUERY_BYTES - 4));
    let good = json!({"scope_query":{"board":board,"text":long}});
    assert!(crate::check_params(command, &good).is_ok());
    assert_eq!(author.execute(INSPECT, &good).unwrap()["scope"], json!({"boards":[board]}));
    for bad in [
        json!(null),
        json!([board, "true"]),
        json!({"board":board}),
        json!({"text":"true"}),
        json!({"board":board,"text":null}),
        json!({"board":board,"text":"true","kind":"clearance_nm"}),
        json!({"board":board,"text":format!("{long} ")}),
    ] {
        let params = json!({"scope_query":bad});
        assert!(matches!(crate::check_params(command, &params), Err(CommandError::InvalidParams(_))), "{params}");
        assert!(matches!(author.execute(INSPECT, &params), Err(CommandError::InvalidParams(_))), "{params}");
    }
    let mut both = good.clone();
    both["resolve"] = json!({"board":board,"kind":"clearance_nm","mode":"live"});
    assert!(matches!(author.execute(INSPECT, &both), Err(CommandError::InvalidParams(_))));

    let elsewhere = Uuid::from_u128(9);
    let error = author.project().unwrap().scope_from_query(elsewhere, "true").unwrap_err();
    assert_eq!((error.kind, error.offset), (UnknownBoard, 0));
    let params = json!({"scope_query":{"board":elsewhere,"text":"true"}});
    assert!(matches!(author.execute(INSPECT, &params), Err(CommandError::NotFound(_))));

    let mut reader = Session::with_scope(crate::SessionScope::ReadOnly);
    reader.open_snapshot(author.snapshot().unwrap());
    let revision = reader.revision();
    assert_eq!(translate(&mut reader, r#"kind = "via""#).unwrap(), json!({"boards":[board],"object_kinds":["via"]}));
    assert_eq!(reader.revision(), revision);
}
