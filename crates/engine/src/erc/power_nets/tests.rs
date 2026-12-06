#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::authoring::{Action, Item, Kind as ItemKind, Primitive, Session as AuthoringSession, publishing::new_library};
use crate::erc::{REPORT, RUN, run};
use crate::library::sources;
use crate::persistence::encode_documents;
use crate::pin_functions;
use crate::schematic::{AlternatePinFunction, ElectricalType, Terminal};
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
fn connect(session: &mut Session, from: (usize, &str), to: (usize, &str)) {
    let (from, to) = (pin_of(session, from.0, from.1), pin_of(session, to.0, to.1));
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

/// Publish a synthetic symbol into `source` through the ordinary preparation and load commands,
/// then place it on the schematic.
fn publish_and_place(session: &mut Session, source: &str, symbol: Item, x_nm: i64) {
    let id = symbol.id.clone();
    let mut documents =
        sources::Documents::from([("library.json".into(), new_library(source, "Synthetic power nets", "MIT OR Apache-2.0").unwrap())]);
    let editor = AuthoringSession::new(symbol, false).unwrap();
    let prepared = session.execute(sources::PREPARE_PUBLICATION, &json!({"item":editor.snapshot().as_ref(),"documents":&documents})).unwrap();
    documents.extend(serde_json::from_value::<sources::Documents>(prepared["documents"].clone()).unwrap());
    let loaded = session.execute(sources::LOAD, &json!({"source":source,"documents":documents})).unwrap();
    let report = loaded.as_array().unwrap().iter().find(|entry| entry["source"] == source).unwrap();
    assert_eq!(report["problems"], json!([]));
    let definition = session.libraries().symbol(source, &id, 1).unwrap();
    apply(
        session,
        PLACE_SYMBOL,
        json!({"library":source,"definition":id,"definition_revision":1,"definition_digest":sources::symbol_digest(&definition).unwrap(),"x_nm":x_nm,"y_nm":0}),
    );
}

/// Publish a synthetic regulator symbol (pin 1 `VIN` power_in, pin 2 `VOUT` power_out) through
/// the ordinary preparation and load commands, then place it. No bundled symbol has a
/// power_out pin, so the fixture authors one.
fn place_regulator(session: &mut Session, x_nm: i64) {
    let mut symbol = Item::new(ItemKind::Symbol).unwrap();
    symbol.id = "regulator".into();
    symbol.name = "Synthetic regulator".into();
    let Some(Primitive::Pin { name, electrical_type, .. }) = symbol.objects.get_mut(&1) else { panic!("fixture needs pin 1") };
    *name = Some("VIN".into());
    *electrical_type = ElectricalType::PowerIn;
    let Some(Primitive::Pin { name, electrical_type, .. }) = symbol.objects.get_mut(&3) else { panic!("fixture needs pin 2") };
    *name = Some("VOUT".into());
    *electrical_type = ElectricalType::PowerOut;
    publish_and_place(session, LIBRARY, symbol, x_nm);
    let definition = session.libraries().symbol(LIBRARY, "regulator", 1).unwrap();
    assert_eq!(definition.pins().iter().map(|pin| pin.electrical_type).collect::<Vec<_>>(), [ElectricalType::PowerIn, ElectricalType::PowerOut]);
}

/// The power-net report of a fresh run on the current revision.
fn report(session: &Session) -> Report {
    run(session.project().unwrap(), session.revision()).power_nets().unwrap().clone()
}

/// Done test: multiple `power_in` pins on a rail with only passives and ordinary power symbols
/// produce one navigable warning naming the rail and explaining the explicit external-supply
/// marker remedy; wiring a `power_out` pin onto that rail clears it.
#[test]
fn power_inputs_on_rail_with_passives_and_power_symbols_warn_until_driven() {
    let mut session = project();
    place(&mut session, "op-amp", 0);
    place(&mut session, "op-amp", 50_800_000);
    place(&mut session, "resistor", 101_600_000);
    place_power(&mut session, "3v3", "+3V3", 152_400_000);
    connect(&mut session, (0, "V+"), (1, "V+"));
    connect(&mut session, (1, "V+"), (2, "1"));
    connect(&mut session, (3, "1"), (0, "V+"));

    let undriven = report(&session);
    assert_eq!(undriven.nets_checked, 1, "unwired V- pins are left to the no-connect rule");
    assert_eq!((undriven.total_findings, undriven.error_count, undriven.warning_count), (1, 0, 1));
    assert!(!undriven.truncated);
    let finding = &undriven.findings[0];
    assert_eq!(finding.rule, RULE_ID);
    assert_eq!(finding.kind, Kind::PowerInputNotDriven);
    assert_eq!(finding.severity, Severity::Warning);
    assert_eq!(finding.net, "+3V3");
    assert!(finding.message.contains("+3V3"), "{}", finding.message);
    assert!(finding.message.contains("external-supply marker"), "{}", finding.message);
    assert_eq!((finding.total_members, finding.members_truncated), (2, false));
    assert_eq!(finding.members.iter().map(|member| member.terminal.as_str()).collect::<Vec<_>>(), ["V+", "V+"]);
    assert_ne!(finding.members[0].part, finding.members[1].part);
    assert!(finding.members.iter().all(|member| member.appearances.len() == 1));
    assert!(finding.key.starts_with("power_nets/power_input_not_driven/"), "{}", finding.key);

    place_regulator(&mut session, 203_200_000);
    connect(&mut session, (4, "2"), (0, "V+"));
    let driven = report(&session);
    assert_eq!(driven.nets_checked, 1);
    assert_eq!((driven.total_findings, driven.error_count, driven.warning_count), (0, 0, 0));
    assert!(driven.findings.is_empty());
}

/// Ordinary power symbols label a rail without supplying it: a bare power symbol on a passive
/// net does not self-flag as a consumer, while `power_in` pins wired only to ordinary `+3V3`
/// and `GND` power symbols produce one warning per undriven rail naming that rail.
#[test]
fn ordinary_power_symbols_label_rails_without_supplying_them() {
    let mut session = project();
    place(&mut session, "resistor", 0);
    place_power(&mut session, "gnd", "GND", 25_400_000);
    connect(&mut session, (1, "1"), (0, "2"));
    let alone = report(&session);
    assert_eq!((alone.nets_checked, alone.total_findings), (0, 0), "a power symbol's own terminal is not a consumer");

    place(&mut session, "op-amp", 50_800_000);
    place_power(&mut session, "3v3", "+3V3", 76_200_000);
    connect(&mut session, (3, "1"), (2, "V+"));
    connect(&mut session, (1, "1"), (2, "V-"));
    let undriven = report(&session);
    assert_eq!((undriven.nets_checked, undriven.total_findings, undriven.error_count, undriven.warning_count), (2, 2, 0, 2));
    let mut nets = undriven.findings.iter().map(|finding| finding.net.as_str()).collect::<Vec<_>>();
    nets.sort_unstable();
    assert_eq!(nets, ["+3V3", "GND"]);
    for finding in &undriven.findings {
        assert_eq!(finding.severity, Severity::Warning);
        assert!(finding.message.contains(&finding.net), "{}", finding.message);
        assert!(finding.message.contains("external-supply marker"), "{}", finding.message);
        assert_eq!(finding.total_members, 1, "power symbol terminal is excluded from members");
    }
}

/// Several unsupplied power inputs on one unnamed net give one warning listing all of them,
/// with a key that does not depend on report order.
#[test]
fn power_inputs_without_any_source_are_one_finding() {
    let mut session = project();
    place(&mut session, "op-amp", 0);
    place(&mut session, "op-amp", 50_800_000);
    connect(&mut session, (0, "V+"), (1, "V+"));
    let first = report(&session);
    assert_eq!((first.nets_checked, first.total_findings, first.error_count, first.warning_count), (1, 1, 0, 1));
    let finding = &first.findings[0];
    assert_eq!(finding.severity, Severity::Warning);
    assert_eq!(finding.total_members, 2);
    assert_eq!(finding.members.iter().map(|member| member.terminal.as_str()).collect::<Vec<_>>(), ["V+", "V+"]);
    assert_ne!(finding.members[0].part, finding.members[1].part);

    place(&mut session, "resistor", 101_600_000);
    let again = report(&session);
    assert_eq!(again.findings[0].key, finding.key, "an unrelated edit keeps the finding key");
}

/// Selected alternate pin functions govern both a pin's effective electrical type (`PowerIn` /
/// `PowerOut`) and the effective pin name reported in finding members.
#[test]
fn alternate_pin_functions_govern_power_role_and_member_name() {
    let mut session = project();
    let item = Item::new(ItemKind::Symbol).unwrap();
    let mut pin1 = item.objects[&1].clone();
    let Primitive::Pin { name, electrical_type, alternates, .. } = &mut pin1 else { panic!("fixture needs pin 1") };
    *name = Some("GPIO1".into());
    *electrical_type = ElectricalType::Bidirectional;
    *alternates = vec![AlternatePinFunction { name: "VDD_ALT".into(), electrical_type: ElectricalType::PowerIn }];
    let mut pin2 = item.objects[&3].clone();
    let Primitive::Pin { name, electrical_type, alternates, .. } = &mut pin2 else { panic!("fixture needs pin 2") };
    *name = Some("AUX_OUT".into());
    *electrical_type = ElectricalType::Passive;
    *alternates = vec![AlternatePinFunction { name: "VREG_OUT".into(), electrical_type: ElectricalType::PowerOut }];
    let mut editor = AuthoringSession::new(item, false).unwrap();
    editor.execute(0, Action::Replace { object: 1, primitive: pin1 }).unwrap();
    editor.execute(1, Action::Replace { object: 3, primitive: pin2 }).unwrap();
    let mut symbol = (*editor.snapshot()).clone();
    symbol.id = "mux-power".into();
    symbol.name = "Alternate power pin test".into();

    publish_and_place(&mut session, "alt-power-test", symbol, 0);
    place(&mut session, "resistor", 50_800_000);
    connect(&mut session, (0, "1"), (1, "1"));

    let part = session.project().unwrap().symbols()[0].component_id();
    let before = report(&session);
    assert_eq!((before.nets_checked, before.total_findings), (0, 0), "primary bidirectional pin is not power_in");

    apply(&mut session, pin_functions::SET, json!({"target":{"part":part,"terminal":"1"},"function":"VDD_ALT"}));
    let as_power_in = report(&session);
    assert_eq!((as_power_in.nets_checked, as_power_in.total_findings, as_power_in.warning_count), (1, 1, 1));
    assert_eq!(as_power_in.findings[0].members[0].terminal, "1");
    assert_eq!(as_power_in.findings[0].members[0].name.as_deref(), Some("VDD_ALT"));

    connect(&mut session, (0, "2"), (0, "1"));
    assert_eq!(report(&session).total_findings, 1, "primary passive pin 2 does not supply the rail");

    apply(&mut session, pin_functions::SET, json!({"target":{"part":part,"terminal":"2"},"function":"VREG_OUT"}));
    let driven = report(&session);
    assert_eq!((driven.nets_checked, driven.total_findings), (1, 0), "alternate power_out pin supplies the rail");

    apply(&mut session, pin_functions::SET, json!({"target":{"part":part,"terminal":"2"},"function":null}));
    assert_eq!(report(&session).total_findings, 1, "clearing the power_out alternate restores the warning");

    apply(&mut session, pin_functions::SET, json!({"target":{"part":part,"terminal":"1"},"function":null}));
    let cleared = report(&session);
    assert_eq!((cleared.nets_checked, cleared.total_findings), (0, 0), "clearing the power_in alternate stops checking the rail");
}

/// Unconnected stacked `power_in` pins on a version-7 symbol share a connectivity net without
/// any wire or net name; they belong to `no_connect` and must not be double-reported by
/// `power_nets` until a wire or authored net label connects them.
#[test]
fn unconnected_v7_stacked_power_in_pins_are_not_double_reported() {
    let mut session = project();
    let source = "stacked-power-test";
    let symbol_doc = json!({
        "format": crate::library::SYMBOL_FORMAT_V7,
        "library": source,
        "id": "stacked-power",
        "revision": 1,
        "name": "Stacked power pins",
        "reference_prefix": "U",
        "default_value": "Stacked",
        "terminals": [
            {"id": "1", "name": "VDD1", "electrical_type": "power_in"},
            {"id": "2", "name": "VDD2", "electrical_type": "power_in"}
        ],
        "units": [{
            "id": "main",
            "drawing": [{"type": "rect", "min_nm": [-5_080_000, -5_080_000], "max_nm": [5_080_000, 5_080_000]}],
            "pins": [
                {"terminal": "1", "at_nm": [-10_160_000, 0]},
                {"terminal": "2", "at_nm": [-10_160_000, 0]}
            ]
        }]
    });
    let documents = sources::Documents::from([
        ("library.json".into(), new_library(source, "Synthetic stacked power", "MIT OR Apache-2.0").unwrap()),
        ("symbols/stacked-power.json".into(), symbol_doc.to_string()),
    ]);
    let loaded = session.execute(sources::LOAD, &json!({"source":source,"documents":documents})).unwrap();
    let load_report = loaded.as_array().unwrap().iter().find(|entry| entry["source"] == source).unwrap();
    assert_eq!(load_report["problems"], json!([]));
    let definition = session.libraries().symbol(source, "stacked-power", 1).unwrap();
    apply(
        &mut session,
        PLACE_SYMBOL,
        json!({"library":source,"definition":"stacked-power","definition_revision":1,"definition_digest":sources::symbol_digest(&definition).unwrap(),"x_nm":0,"y_nm":0}),
    );

    let proj = session.project().unwrap();
    assert_eq!(proj.symbols()[0].definition.format_version, 7);
    let graph = proj.borrowed_electrical_connectivity();
    assert!(graph.net_index_for(pin_of(&session, 0, "1")).is_some(), "v7 stacked pins form a shared-contact net in connectivity");
    let nc = proj.check_no_connects(session.revision());
    assert_eq!(nc.total_findings, 2, "bare stacked pins stay unconnected in no_connect");
    let bare = report(&session);
    assert_eq!((bare.nets_checked, bare.total_findings), (0, 0), "bare stacked power_in pins must not be double-reported by power_nets");

    place(&mut session, "resistor", 50_800_000);
    connect(&mut session, (0, "1"), (1, "1"));
    let nc_wired = session.project().unwrap().check_no_connects(session.revision());
    assert!(
        !nc_wired.findings.iter().any(|finding| finding.target.part == session.project().unwrap().symbols()[0].component_id()),
        "wiring one stacked pin connects both"
    );
    let wired = report(&session);
    assert_eq!((wired.nets_checked, wired.total_findings, wired.warning_count), (1, 1, 1));
    assert_eq!(wired.findings[0].total_members, 2);
}

/// The report names the revision it ran on, and running it through the shared command never
/// changes the project, its revision or its undo history. Two runs give identical bytes.
#[test]
fn erc_run_leaves_revision_and_undo_untouched() {
    let mut session = project();
    place(&mut session, "op-amp", 0);
    place(&mut session, "resistor", 50_800_000);
    connect(&mut session, (0, "V+"), (1, "1"));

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
    assert_eq!(result["error_count"], 0);
    assert_eq!(result["warning_count"], 1);
    assert_eq!(result["findings"][0]["kind"], "power_input_not_driven");
    assert_eq!(result["findings"][0]["severity"], "warning");
    assert!(result["findings"][0]["message"].as_str().unwrap().contains("external-supply marker"));
    assert_eq!(result["findings"][0]["members"][0]["terminal"], "V+");
}
