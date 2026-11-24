#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::authoring::{Action, Item, Kind as ItemKind, Primitive, Session as AuthoringSession, publishing::new_library};
use crate::erc::{REPORT, RUN, run};
use crate::library::sources;
use crate::persistence::encode_documents;
use crate::schematic::{ElectricalType, Point, Terminal};
use crate::{CONNECT_PINS, PLACE_SYMBOL, Session};
use serde_json::{Value, json};
use std::sync::Arc;

const LIBRARY: &str = "power-nets-test";

/// Submit a revision-checked command through the shared `Session::apply` path.
fn apply(session: &mut Session, command: &str, mut params: Value) {
    params["expected_revision"] = json!(session.revision());
    session.apply(command, &params).unwrap();
}

/// A new project with nothing placed.
fn project() -> Session {
    let mut session = Session::default();
    session.apply("project.new", &json!({})).unwrap();
    session
}

/// The terminal numbered `number` on the `index`-th placed symbol.
fn pin_of(session: &Session, index: usize, number: &str) -> Terminal {
    session.project().unwrap().symbols()[index].terminals().into_iter().find(|terminal| terminal.number() == number).unwrap()
}

/// Join two terminals with one wire through the shared command.
fn connect(session: &mut Session, from: Terminal, to: Terminal) {
    apply(session, CONNECT_PINS, json!({"from": from.inspect(), "to": to.inspect()}));
}

/// Place a bundled symbol from the default library.
fn place(session: &mut Session, definition: &str, x_nm: i64) {
    apply(session, PLACE_SYMBOL, json!({"definition": definition, "x_nm": x_nm, "y_nm": 0}));
}

/// Place a bundled power symbol whose Value names its global supply.
fn place_power(session: &mut Session, id: &str, value: &str, x_nm: i64) {
    let definition = session.libraries().latest_symbol("power", id).unwrap();
    apply(
        session,
        PLACE_SYMBOL,
        json!({"library":"power","definition":id,"definition_revision":definition.revision(),"definition_digest":sources::symbol_digest(&definition).unwrap(),"value":value,"x_nm":x_nm,"y_nm":0}),
    );
}

/// Publish a synthetic regulator symbol (pin 1 `VIN` power_in, pin 2 `VOUT` power_out) through
/// the ordinary preparation and load commands, then place it. No bundled symbol has a
/// power_out pin, so the fixture authors one.
fn place_regulator(session: &mut Session, x_nm: i64) {
    let mut documents =
        sources::Documents::from([("library.json".into(), new_library(LIBRARY, "Synthetic power nets", "MIT OR Apache-2.0").unwrap())]);
    let mut symbol = Item::new(ItemKind::Symbol).unwrap();
    symbol.id = "regulator".into();
    symbol.name = "Synthetic regulator".into();
    let Some(Primitive::Pin { name, electrical_type, .. }) = symbol.objects.get_mut(&1) else { panic!("fixture needs a pin") };
    *name = Some("VIN".into());
    *electrical_type = ElectricalType::PowerIn;
    let mut editor = AuthoringSession::new(symbol, false).unwrap();
    editor
        .execute(
            editor.revision(),
            Action::Insert {
                primitive: Primitive::Pin {
                    number: "2".into(),
                    name: Some("VOUT".into()),
                    electrical_type: ElectricalType::PowerOut,
                    alternates: Vec::new(),
                    at: Point { x_nm: 5_080_000, y_nm: 0 },
                    appearance: None,
                },
            },
        )
        .unwrap();
    let prepared = session.execute(sources::PREPARE_PUBLICATION, &json!({"item":editor.snapshot().as_ref(),"documents":&documents})).unwrap();
    documents.extend(serde_json::from_value::<sources::Documents>(prepared["documents"].clone()).unwrap());
    let loaded = session.execute(sources::LOAD, &json!({"source":LIBRARY,"documents":documents})).unwrap();
    let source = loaded.as_array().unwrap().iter().find(|source| source["source"] == LIBRARY).unwrap();
    assert_eq!(source["problems"], json!([]));
    let definition = session.libraries().symbol(LIBRARY, "regulator", 1).unwrap();
    assert_eq!(definition.pins().iter().map(|pin| pin.electrical_type).collect::<Vec<_>>(), [ElectricalType::PowerIn, ElectricalType::PowerOut]);
    apply(
        session,
        PLACE_SYMBOL,
        json!({"library":LIBRARY,"definition":"regulator","definition_revision":1,"definition_digest":sources::symbol_digest(&definition).unwrap(),"x_nm":x_nm,"y_nm":0}),
    );
}

/// The power-net report of a fresh run on the current revision.
fn report(session: &Session) -> Report {
    run(session.project().unwrap(), session.revision()).power_nets().unwrap().clone()
}

/// Done test: an op-amp's V+ on a net with only a resistor is one error naming the net and
/// the V+ pin; wiring a regulator's power_out pin onto that net clears it.
#[test]
fn power_input_on_passive_net_is_error_until_a_regulator_drives_it() {
    let mut session = project();
    place(&mut session, "op-amp", 0);
    place(&mut session, "resistor", 50_800_000);
    connect(&mut session, pin_of(&session, 0, "V+"), pin_of(&session, 1, "1"));

    let undriven = report(&session);
    assert_eq!(undriven.nets_checked, 1, "V- is on no net and is left to the no-connect rule");
    assert_eq!((undriven.total_findings, undriven.error_count, undriven.warning_count), (1, 1, 0));
    assert!(!undriven.truncated);
    let finding = &undriven.findings[0];
    assert_eq!(finding.rule, RULE_ID);
    assert_eq!(finding.kind, Kind::PowerInputNotDriven);
    assert_eq!(finding.severity, Severity::Error);
    let project = session.project().unwrap();
    let net = project.borrowed_electrical_connectivity();
    let index = net.net_index_for(pin_of(&session, 0, "V+")).unwrap();
    assert_eq!(finding.net, net.net_name(index));
    assert_eq!((finding.total_members, finding.members_truncated), (1, false));
    let op_amp = project.components().next().unwrap();
    assert_eq!(finding.members[0].part, op_amp.id());
    assert_eq!(finding.members[0].reference, op_amp.reference());
    assert_eq!(finding.members[0].terminal, "V+");
    assert_eq!(finding.members[0].appearances.len(), 1);
    assert!(finding.key.starts_with("power_nets/power_input_not_driven/"), "{}", finding.key);

    place_regulator(&mut session, 101_600_000);
    connect(&mut session, pin_of(&session, 2, "2"), pin_of(&session, 0, "V+"));
    let driven = report(&session);
    assert_eq!(driven.nets_checked, 1);
    assert_eq!(driven.total_findings, 0);
    assert!(driven.findings.is_empty());
}

/// A power symbol declares the supply of the net it sits on: its own power_in terminal is the
/// source, not a consumer, and a consumer wired to it is supplied.
#[test]
fn power_symbol_supplies_its_net() {
    let mut session = project();
    place(&mut session, "resistor", 0);
    place_power(&mut session, "gnd", "GND", 25_400_000);
    connect(&mut session, pin_of(&session, 1, "1"), pin_of(&session, 0, "2"));
    let alone = report(&session);
    assert_eq!((alone.nets_checked, alone.total_findings), (0, 0), "a power symbol's own terminal is not a consumer");

    place(&mut session, "op-amp", 50_800_000);
    place_power(&mut session, "3v3", "+3V3", 76_200_000);
    connect(&mut session, pin_of(&session, 3, "1"), pin_of(&session, 2, "V+"));
    connect(&mut session, pin_of(&session, 1, "1"), pin_of(&session, 2, "V-"));
    let supplied = report(&session);
    assert_eq!((supplied.nets_checked, supplied.total_findings), (2, 0));
}

/// Several unsupplied power inputs on one net give one finding listing all of them, with a
/// key that does not depend on report order.
#[test]
fn power_inputs_without_any_source_are_one_finding() {
    let mut session = project();
    place(&mut session, "op-amp", 0);
    place(&mut session, "op-amp", 50_800_000);
    connect(&mut session, pin_of(&session, 0, "V+"), pin_of(&session, 1, "V+"));
    let first = report(&session);
    assert_eq!((first.nets_checked, first.total_findings), (1, 1));
    let finding = &first.findings[0];
    assert_eq!(finding.total_members, 2);
    assert_eq!(finding.members.iter().map(|member| member.terminal.as_str()).collect::<Vec<_>>(), ["V+", "V+"]);
    assert_ne!(finding.members[0].part, finding.members[1].part);

    place(&mut session, "resistor", 101_600_000);
    let again = report(&session);
    assert_eq!(again.findings[0].key, finding.key, "an unrelated edit keeps the finding key");
}

/// The report names the revision it ran on, and running it through the shared command never
/// changes the project, its revision or its undo history. Two runs give identical bytes.
#[test]
fn erc_run_leaves_revision_and_undo_untouched() {
    let mut session = project();
    place(&mut session, "op-amp", 0);
    place(&mut session, "resistor", 50_800_000);
    connect(&mut session, pin_of(&session, 0, "V+"), pin_of(&session, 1, "1"));

    let before = session.snapshot().unwrap();
    let bytes = encode_documents(before.clone()).unwrap();
    let inspected = session.inspect();
    let revision = session.revision();
    let ran = session.execute(RUN, &json!({})).unwrap();
    let again = session.execute(RUN, &json!({})).unwrap();
    assert_eq!(serde_json::to_vec(&ran).unwrap(), serde_json::to_vec(&again).unwrap());
    assert_eq!(session.execute(REPORT, &json!({})).unwrap(), ran);
    assert_eq!(session.revision(), revision);
    assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), bytes);
    assert_eq!(session.inspect(), inspected, "running ERC must not edit the project or its undo history");

    let entry = ran["erc_report"]["rules"].as_array().unwrap().iter().find(|entry| entry["rule"] == RULE_ID).unwrap();
    assert_eq!(entry["title"], "Power and ground nets");
    assert_eq!(entry["total_findings"], 1);
    let result = &entry["result"]["power_nets_check"];
    assert_eq!(result["revision"], revision);
    assert_eq!(result["project"], json!(before.id()));
    assert_eq!(result["findings"][0]["kind"], "power_input_not_driven");
    assert_eq!(result["findings"][0]["severity"], "error");
    assert_eq!(result["findings"][0]["members"][0]["terminal"], "V+");
}
