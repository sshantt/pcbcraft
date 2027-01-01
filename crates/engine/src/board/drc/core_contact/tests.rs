use super::*;
use crate::{
    ASSIGN_FOOTPRINT, CHECK_DESIGN, INITIALIZE_BOARD_SETUP, PLACE_ASSIGNED_FOOTPRINT, PLACE_RESISTOR, SET_BOARD_SETUP, Session,
    board::{definition::basic_components, drc::Kind, setup::tests::metal_base::aluminium, track::tests::view, update::INITIALIZE_BASELINE},
    persistence::{decode_documents, encode_documents},
};
use serde_json::{Value, json};

/// Open a standalone definition in the same authoring session used by the shared editor command.
fn editor() -> Result<crate::authoring::Session, Box<dyn std::error::Error>> {
    let definition = basic_components("resistor-0402").ok_or("fixture footprint missing")?;
    let item = crate::authoring::Item::edit_footprint(&definition)?;
    Ok(crate::authoring::Session::new(item, true)?)
}

/// Toggle pad 1 through the production revision-checked authoring transaction.
fn mark(s: &mut crate::authoring::Session, enabled: bool) -> Result<(), Box<dyn std::error::Error>> {
    use crate::authoring::{Action, Primitive};
    let item = s.snapshot();
    let Some((&object, Primitive::Pad { pad })) =
        item.objects.iter().find(|(_, primitive)| matches!(primitive, Primitive::Pad { pad } if pad.number == "1"))
    else {
        return Err("fixture pad missing".into());
    };
    let mut pad = pad.clone();
    pad.core_contact = enabled;
    s.execute(s.revision(), Action::Replace { object, primitive: Primitive::Pad { pad } })?;
    Ok(())
}

/// Build placements, labels and setup through production commands. The source supplies a
/// synthetic footprint with only pad 1 marked; the two lands never overlap across placements.
pub(in crate::board::drc) fn fixture(second_name: &str, metal_base: bool) -> Result<Session, Box<dyn std::error::Error>> {
    let mut s = Session::default();
    s.apply("project.new", &json!({"create_board":true}))?;
    let mut editor = editor()?;
    mark(&mut editor, true)?;
    let mut source = editor.snapshot().export_native()?;
    source["library"] = json!("core-test");
    let manifest = json!({"format":"pcbcraft-library/1","id":"core-test","name":"Core test","license":source["license"]});
    s.execute(
        crate::library::sources::LOAD,
        &json!({"source":"core-test","documents":{
            "library.json":manifest.to_string(),"footprints/resistor-0402.json":source.to_string()
        }}),
    )?;
    s.apply(INITIALIZE_BOARD_SETUP, &json!({"copper_layers":2,"expected_revision":s.revision()}))?;
    if metal_base {
        let metal = aluminium(&s);
        s.apply(SET_BOARD_SETUP, &json!({"setup":metal,"expected_revision":s.revision()}))?;
    }
    for (name, x) in [("GND", 0), (second_name, 20_000_000)] {
        s.apply(PLACE_RESISTOR, &json!({"x_nm":x,"y_nm":0,"expected_revision":s.revision()}))?;
        let project = s.project().ok_or("project missing")?;
        let symbol = project.symbols().last().ok_or("symbol missing")?;
        let component = format!("component-{}", symbol.component);
        let at = project.terminal_position(symbol.terminals()[0]).ok_or("terminal missing")?;
        s.apply(crate::net_labels::ADD, &json!({"name":name,"style":"global","x_nm":at.x_nm,"y_nm":at.y_nm,"expected_revision":s.revision()}))?;
        s.apply(
            ASSIGN_FOOTPRINT,
            &json!({"component":component,"library":"core-test","definition":"resistor-0402",
                "definition_revision":source["revision"],"mapping":{"1":"1","2":"2"},"expected_revision":s.revision()}),
        )?;
        s.apply(PLACE_ASSIGNED_FOOTPRINT, &json!({"component":component,"x_nm":x,"y_nm":0,"expected_revision":s.revision()}))?;
    }
    Ok(s)
}

/// Select only core findings returned by the shared synchronous command.
fn findings(s: &mut Session) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let report = s.execute(CHECK_DESIGN, &json!({}))?;
    Ok(report["design_check"]["violations"]
        .as_array()
        .ok_or("report missing violations")?
        .iter()
        .filter(|v| v["kind"] == "core_short")
        .cloned()
        .collect())
}

/// Return the resumable core-DRC result and verify the stage observes one pad per budget unit.
fn resumable_findings(s: &Session) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let mut job = s.design_check_job(&json!({}))?;
    let mut core_steps = 0;
    let mut preparation_steps = 0;
    for _ in 0..1000 {
        let before = job.progress();
        if job.step(1) {
            break;
        }
        let after = job.progress();
        if before.stage == "Metal-base contacts" && after.stage == before.stage {
            assert_eq!(after.completed, before.completed + 1);
            assert!(job.take_report().is_none());
            core_steps += 1;
        }
        if before.stage == "Preparing metal-base report" {
            if after.stage == before.stage {
                assert_eq!(after.completed, before.completed + 1);
            } else {
                assert_eq!(before.completed + 1, before.total);
            }
            assert!(job.take_report().is_none());
            preparation_steps += 1;
        }
    }
    assert!(core_steps > 0, "the contact stage must yield before exhausting its work");
    assert!(preparation_steps >= 4, "two items and at least one net must yield independently");
    let report = job.take_report().ok_or("resumable check did not finish")?;
    Ok(report.violations.into_iter().filter(|finding| finding.kind == Kind::CoreShort).map(serde_json::to_value).collect::<Result<_, _>>()?)
}

/// Confirm that the edited live graph merges the two marked terminals into one net.
fn assert_live_merge(s: &Session) -> Result<(), Box<dyn std::error::Error>> {
    let project = s.project().ok_or("project missing")?;
    let graph = project.electrical_connectivity();
    let indices: Vec<_> = project.symbols().iter().map(|symbol| graph.net_index_for(symbol.terminals()[0])).collect();
    assert_eq!(indices.len(), 2);
    assert!(indices[0].is_some());
    assert_eq!(indices[0], indices[1]);
    Ok(())
}

/// A pending schematic merge cannot change the accepted short or inspection, even after reopen.
#[test]
fn core_contact_distinct_nets_survive_acceptance_and_reopen() -> Result<(), Box<dyn std::error::Error>> {
    let mut rigid = fixture("VOUT", false)?;
    assert!(findings(&mut rigid)?.is_empty());
    assert!(rigid.inspect()["project"]["board"].get("core_connected_nets").is_none());
    let mut s = fixture("VOUT", true)?;
    let live = findings(&mut s)?;
    assert_eq!(live.len(), 1);
    assert_eq!(live[0]["items"].as_array().map(Vec::len), Some(2));
    let names = view(&s).core_connected_nets().into_iter().map(|net| net.name).collect::<BTreeSet<_>>();
    assert_eq!(names, BTreeSet::from(["GND".to_owned(), "VOUT".to_owned()]));
    assert_eq!(s.inspect()["project"]["board"]["core_connected_nets"], live[0]["nets"]);
    s.apply(INITIALIZE_BASELINE, &json!({"expected_revision":s.revision()}))?;
    let accepted = findings(&mut s)?;
    assert_eq!(accepted.len(), 1);
    let old = s.project().and_then(|p| p.net_labels().iter().find(|label| label.name == "VOUT")).ok_or("VOUT label missing")?;
    let rename = json!({"id":old.object_id(),"name":"GND","style":"global","x_nm":old.at.x_nm,"y_nm":old.at.y_nm,"expected_revision":s.revision()});
    s.apply(crate::net_labels::SET, &rename)?;
    assert_live_merge(&s)?;
    assert_eq!(findings(&mut s)?, accepted);
    assert_eq!(s.inspect()["project"]["board"]["core_connected_nets"], accepted[0]["nets"]);
    assert_eq!(resumable_findings(&s)?, accepted);
    let saved = encode_documents(s.snapshot().ok_or("missing snapshot")?)?;
    let reopened = decode_documents(&saved)?;
    assert_eq!(encode_documents(reopened.clone())?, saved);
    s.open_snapshot(reopened);
    assert_live_merge(&s)?;
    assert_eq!(findings(&mut s)?, accepted);
    assert_eq!(s.inspect()["project"]["board"]["core_connected_nets"], accepted[0]["nets"]);
    assert_eq!(resumable_findings(&s)?, accepted);
    Ok(())
}

/// The single real core finding must retain its details even if pushed after a full detail page.
#[test]
fn core_contact_short_survives_report_cap() -> Result<(), Box<dyn std::error::Error>> {
    use crate::board::drc::{Findings, MAX_LISTED};
    let mut s = fixture("VOUT", true)?;
    let expected = findings(&mut s)?.into_iter().next().ok_or("missing core short")?;
    let mut job = s.design_check_job(&json!({}))?;
    for _ in 0..1000 {
        if job.step(32) {
            break;
        }
    }
    let report = job.take_report().ok_or("missing checker report")?;
    let core_short = report.violations.into_iter().find(|finding| finding.kind == Kind::CoreShort).ok_or("missing typed core short")?;
    let mut listed = Findings::default();
    for _ in 0..=MAX_LISTED {
        listed.push(Violation {
            origin: crate::board::drc::Origin::Standard,
            kind: Kind::Clearance,
            message: "Clearance".into(),
            at: core_short.at,
            items: vec![],
            clearance: None,
            nets: vec![],
            measure: None,
        });
    }
    listed.push(core_short);
    let result = listed.finish(view(&s), view(&s).effective_rules(), None);
    assert_eq!(result.violations.len(), MAX_LISTED);
    assert_eq!(result.total, MAX_LISTED + 2);
    assert_eq!(result.counts[&Kind::Clearance], MAX_LISTED + 1);
    assert_eq!(result.counts[&Kind::CoreShort], 1);
    assert_eq!(serde_json::to_value(&result.violations[0])?, expected);
    Ok(())
}

/// Board-owned pads have no component terminals but still participate in intended membership.
#[test]
fn core_contact_local_nets() -> Result<(), Box<dyn std::error::Error>> {
    use crate::board::local_nets::{LocalNets, Row};
    use std::sync::Arc;
    for second in [1, 2] {
        let mut s = fixture("VOUT", true)?;
        let mut snapshot = s.snapshot().ok_or("missing snapshot")?;
        let board = Arc::make_mut(&mut Arc::make_mut(&mut snapshot).board);
        let mut rows = vec![Row::Net { id: 1, name: "Local A".into() }, Row::Net { id: 2, name: "Local B".into() }];
        for (placement, net) in board.footprints.iter_mut().zip([1, second]) {
            placement.component = 0;
            placement.board_reference = Some(format!("J{}", placement.id));
            placement.mapping = Some(BTreeMap::new());
            rows.push(Row::Pad { footprint: placement.id, pad: "1".into(), net });
        }
        board.local_nets = Arc::new(LocalNets::from_rows(rows, board)?);
        s.open_snapshot(snapshot);
        let nets = view(&s).core_connected_nets();
        assert_eq!(nets.len(), second as usize);
        assert!(nets.iter().all(|net| net.terminals.is_empty()));
        assert_eq!(nets[0].name, "Local A");
        let sync = findings(&mut s)?;
        assert_eq!(resumable_findings(&s)?, sync);
        if second == 1 {
            assert!(sync.is_empty());
        } else {
            assert_eq!(nets[1].name, "Local B");
            assert_eq!(sync.len(), 1);
            assert_eq!(sync[0]["nets"], serde_json::to_value(nets)?);
            assert_eq!(sync[0]["items"].as_array().map(Vec::len), Some(2));
        }
    }
    Ok(())
}

/// Only the auxiliary pad touches the core. Its accepted jumper supplies the intended net.
#[test]
fn core_contact_accepted_jumper() -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    let mut s = fixture("VOUT", true)?;
    s.apply(INITIALIZE_BASELINE, &json!({"expected_revision":s.revision()}))?;
    let mut snapshot = s.snapshot().ok_or("missing snapshot")?;
    let board = Arc::make_mut(&mut Arc::make_mut(&mut snapshot).board);
    let key = board.footprints[0].key().ok_or("missing key")?;
    let definition = Arc::make_mut(board.definitions.get_mut(&key).ok_or("missing definition")?);
    let marked = definition.pads.iter_mut().find(|pad| pad.core_contact).ok_or("missing contact")?;
    let mut auxiliary = marked.clone();
    marked.core_contact = false;
    auxiliary.number = "3".into();
    auxiliary.center.y_nm += 3_000_000;
    definition.pads.push(auxiliary);
    definition.jumper_groups = vec![crate::board::pad_groups::Group { id: "bridge".into(), pads: vec!["1".into(), "3".into()] }];
    s.open_snapshot(snapshot);
    let nets = view(&s).core_connected_nets();
    assert_eq!(nets.len(), 2);
    assert!(nets.iter().all(|net| net.terminals.is_empty()));
    assert_eq!(nets.iter().map(|net| net.name.as_str()).collect::<BTreeSet<_>>(), BTreeSet::from(["GND", "VOUT"]));
    let sync = findings(&mut s)?;
    assert_eq!(sync.len(), 1);
    assert_eq!(sync[0]["nets"], serde_json::to_value(nets)?);
    assert_eq!(resumable_findings(&s)?, sync);
    Ok(())
}

/// Budget one covers preparation, digest, filtering, page insertion and disposal of detail
/// that a cursor, an unresolved oversized cursor or a filter keeps off the page.
#[test]
fn core_contact_large_report_preparation_is_bounded() -> Result<(), Box<dyn std::error::Error>> {
    let s = fixture("VOUT", true)?;
    let view = view(&s);
    let mut contacts = Contacts { at: Some(Point { x_nm: 0, y_nm: 0 }), ..Contacts::default() };
    for component in 1..=2048 {
        contacts.items.insert(format!("footprint-{component}:1"));
        contacts.terminals.entry(component as usize % 2).or_default().insert(TerminalKey { component, terminal: "1".into() });
        contacts.terminal_count += 1;
    }
    use crate::board::drc::{Cursor, Filter, Findings, Page, Severity};
    let after = Cursor((Kind::CoreShort, 0, 0, Vec::new(), 0));
    let unresolved = Cursor((Kind::Clearance, 0, 0, vec!["@finding:".into()], 0));
    let last = contacts.clone().short(view).and_then(|short| short.nets.last().map(|net| net.name.clone())).ok_or("missing net")?;
    let net = |name: &str| Some(Filter { nets: BTreeSet::from([name.to_owned()]), ..Filter::default() });
    let kind = |kind| Some(Filter { kinds: BTreeSet::from([kind]), ..Filter::default() });
    let warnings = Some(Filter { severities: BTreeSet::from([Severity::Warning]), ..Filter::default() });
    let item = "footprint-2048:1";
    for (cursor, filter, net_item, listed) in [
        (None, None, None, true),
        (Some(after), None, None, false),
        (Some(unresolved), None, None, false),
        (None, net(&last), None, true),
        (None, net("No such net"), None, false),
        (None, net("Net of one pad"), Some(item), true),
        (None, kind(Kind::CoreShort), None, true),
        (None, kind(Kind::Clearance), None, false),
        (None, warnings, None, false),
    ] {
        let page = Page { after: cursor, ..Page::default() };
        let net_items = Arc::new(net_item.into_iter().map(str::to_owned).collect());
        let collector = || Findings { filter: filter.clone(), net_items: Arc::clone(&net_items), ..Findings::new(page.clone()) };
        let mut sync = collector();
        sync.push(contacts.clone().short(view).ok_or("missing short")?);
        assert_eq!(sync.listed.len(), usize::from(listed));
        let mut found = collector();
        let mut preparation = Preparation::new(contacts.clone());
        let digest_end = 4096 + 6 + 4096 + 5;
        assert_eq!(preparation.progress(), (0, digest_end));
        let total = digest_end + if listed { 0 } else { 4096 + 2 };
        for expected in 1..=total {
            assert_eq!(preparation.step(view, 1, &mut found), expected == total);
            assert_eq!(preparation.progress().0, expected);
            assert_eq!(found.overall_counts.contains_key(&Kind::CoreShort), expected >= digest_end);
        }
        assert_eq!(preparation.progress(), (total, total));
        assert_eq!(found.fingerprint, sync.fingerprint);
        assert_eq!(found.before, sync.before);
        assert_eq!(found.total, sync.total);
        assert_eq!(found.overall_counts, sync.overall_counts);
        assert_eq!(found.counts, sync.counts);
        assert_eq!(found.listed, sync.listed);
    }
    Ok(())
}

/// Filters choose the listed core short identically in both checkers without changing the
/// board-wide counts, so a filtered metal-base report never reads as a pass.
#[test]
fn core_contact_filters_match_between_checkers() -> Result<(), Box<dyn std::error::Error>> {
    let mut s = fixture("VOUT", true)?;
    for (params, listed) in [
        (json!({"kinds":[]}), 1),
        (json!({"kinds":["core_short"]}), 1),
        (json!({"kinds":["core_short"],"nets":["VOUT"]}), 1),
        (json!({"kinds":["core_short"],"nets":["No such net"]}), 0),
        (json!({"kinds":["core_short"],"severities":["warning"]}), 0),
        (json!({"kinds":["clearance"]}), 0),
    ] {
        let sync = s.execute(CHECK_DESIGN, &params)?["design_check"].clone();
        let count = sync["violations"].as_array().ok_or("missing violations")?.iter().filter(|finding| finding["kind"] == "core_short").count();
        assert_eq!(count, listed, "{params}");
        assert_eq!(sync["overall"]["counts"]["core_short"], 1, "{params}");
        assert_eq!(sync["overall"]["passed"], false, "{params}");
        for budget in [1, 4096] {
            let mut job = s.design_check_job(&params)?;
            assert!((0..100_000).any(|_| job.step(budget)), "resumable check did not finish");
            assert_eq!(serde_json::to_value(job.take_report().ok_or("missing report")?)?, sync, "{params} budget={budget}");
        }
    }
    Ok(())
}

/// Parallel clearance workers merge around the serial core-short finding without disturbing its
/// slot-zero priority, board-wide counts, net filters or report fingerprint.
#[test]
fn core_contact_matches_across_parallel_workers_and_resumable_checker() -> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        ADD_TRACKS,
        board::{
            drc::CLEARANCE_CHUNKS_MERGED,
            setup::{LayerPurpose, Side},
        },
    };

    let mut s = fixture("VOUT", true)?;
    let front = view(&s)
        .layers()
        .into_iter()
        .find(|layer| layer.purpose == LayerPurpose::Copper && layer.side == Some(Side::Front))
        .ok_or("missing front copper layer")?
        .id;
    // 16 columns x 64 segments supply four native clearance chunks (256 items per worker).
    // The first two columns in each group of four leave a 100 um gap between 200 um tracks.
    for group in 0..4_i64 {
        for offset in [0, 300_000, 4_000_000, 6_000_000] {
            let x = 40_000_000 + group * 8_000_000 + offset;
            let points: Vec<_> = (0..=64_i64).map(|step| Point { x_nm: x, y_nm: step * 1_000_000 }).collect();
            s.apply(ADD_TRACKS, &json!({"layer":front,"width_nm":200_000,"points":points,"expected_revision":s.revision()}))?;
        }
    }
    assert_eq!(view(&s).tracks().len(), 1024);

    for params in [json!({}), json!({"limit":1}), json!({"nets":["VOUT"]})] {
        CLEARANCE_CHUNKS_MERGED.set(0);
        let serial = s.check_design_with_workers(&params, 1)?;
        assert_eq!(CLEARANCE_CHUNKS_MERGED.get(), 0, "{params}");
        let parallel = s.check_design_with_workers(&params, 4)?;
        assert_eq!(CLEARANCE_CHUNKS_MERGED.get(), if cfg!(target_arch = "wasm32") { 0 } else { 4 }, "{params}");
        assert_eq!(parallel, serial, "{params}");
        let mut job = s.design_check_job(&params)?;
        assert!((0..100_000).any(|_| job.step(4096)), "resumable check did not finish");
        assert_eq!(serde_json::to_value(job.take_report().ok_or("missing report")?)?, serial, "{params}");
        let violations = serial["violations"].as_array().ok_or("missing violations")?;
        assert_eq!(violations.first().and_then(|finding| finding["kind"].as_str()), Some("core_short"), "{params}");
        if params.get("limit").is_some() {
            assert_eq!(violations.len(), 1);
            assert!(serial["next"].is_string());
        }
        let counts = if params.get("nets").is_some() {
            assert_eq!(serial["counts"]["core_short"], 1);
            assert_eq!(serial["counts"]["clearance"].as_u64().unwrap_or(0), 0);
            &serial["overall"]["counts"]
        } else {
            &serial["counts"]
        };
        assert_eq!(counts["core_short"], 1, "{params}");
        assert!(counts["clearance"].as_u64().unwrap_or(0) >= 4 * 64, "{params}: {counts}");
    }
    Ok(())
}

/// Joining two marked pads on the same intended net is not a short.
#[test]
fn core_contact_same_net_is_clean() -> Result<(), Box<dyn std::error::Error>> {
    let mut s = fixture("GND", true)?;
    assert!(findings(&mut s)?.is_empty());
    let nets = view(&s).core_connected_nets();
    assert_eq!(nets.len(), 1);
    assert_eq!(nets[0].terminals.len(), 2);
    Ok(())
}

/// Editable footprint drafts upgrade to /21 when marked, and return to /1 on undo or clearing.
/// Undo restores the authored content; the allocation watermark never rewinds.
#[test]
fn core_contact_authoring_format_is_undoable() -> Result<(), Box<dyn std::error::Error>> {
    use crate::authoring::{Action, Item};
    let mut s = editor()?;
    let before = s.snapshot().encode()?;
    assert_eq!(serde_json::from_slice::<Value>(&before)?["format"], "pcbcraft-library-item/1");
    assert_eq!(s.snapshot().footprint()?.format, "pcbcraft-footprint/22");
    mark(&mut s, true)?;
    let saved = s.snapshot().encode()?;
    let mut value: Value = serde_json::from_slice(&saved)?;
    assert_eq!(value["format"], "pcbcraft-library-item/21");
    assert_eq!(Item::decode(&saved)?.encode()?, saved);
    for legacy in [
        "pcbcraft-library-item/1",
        "pcbcraft-library-item/7",
        "pcbcraft-library-item/10",
        "pcbcraft-library-item/13",
        "pcbcraft-library-item/18",
        "pcbcraft-library-item/19",
    ] {
        value["format"] = json!(legacy);
        assert_eq!(Item::decode(&serde_json::to_vec(&value)?).err().as_deref(), Some("Invalid or oversized native library item."));
    }
    s.execute(s.revision(), Action::Undo)?;
    let mut undone: Value = serde_json::from_slice(&s.snapshot().encode()?)?;
    let mut original: Value = serde_json::from_slice(&before)?;
    assert_eq!(undone["format"], "pcbcraft-library-item/1");
    let (undone_allocation, original_allocation) = (undone["allocation"].take(), original["allocation"].take());
    assert_eq!(undone, original);
    assert_eq!(undone_allocation["object"], original_allocation["object"]);
    let revision = |allocation: &Value| allocation["revision"].as_u64().ok_or("missing allocation revision");
    assert!(revision(&undone_allocation)? >= revision(&original_allocation)?);
    s.execute(s.revision(), Action::Redo)?;
    assert_eq!(s.snapshot().footprint()?.format, "pcbcraft-footprint/27");
    mark(&mut s, false)?;
    let after: Value = serde_json::from_slice(&s.snapshot().encode()?)?;
    let before: Value = serde_json::from_slice(&before)?;
    assert_eq!(after["format"], "pcbcraft-library-item/1");
    let exported = s.snapshot().export_native()?;
    assert_eq!(exported["format"], "pcbcraft-footprint/22");
    assert!(exported["pads"][0].get("core_contact").is_none());
    assert_eq!(after["format"], before["format"]);
    assert_eq!(after["objects"], before["objects"]);
    Ok(())
}

/// Published versions retain their wire shapes. Current assets can combine contacts, holes and orientation.
#[test]
fn core_contact_footprint_roundtrip_preserves_published_formats() -> Result<(), Box<dyn std::error::Error>> {
    use crate::board::definition::{read_saved, write_saved};
    let base = basic_components("resistor-0402").ok_or("fixture footprint missing")?;
    let legacy_bytes = write_saved(&base)?;
    let mut mixed: Value = serde_json::from_slice(&legacy_bytes)?;
    assert_eq!(write_saved(&*read_saved(&legacy_bytes)?)?, legacy_bytes);
    let read = |value: &Value| read_saved(value.to_string().as_bytes());
    let roundtrip = |value: &Value| -> Result<(), Box<dyn std::error::Error>> {
        let parsed = read(value)?;
        let bytes = write_saved(&parsed)?;
        assert_eq!(serde_json::from_slice::<Value>(&bytes)?, *value);
        assert_eq!(write_saved(&*read_saved(&bytes)?)?, bytes);
        Ok(())
    };
    mixed["format"] = json!("pcbcraft-footprint/6");
    mixed["pads"][0]["copper"] = json!("all_copper");
    mixed["pads"][0]["plated_slot"] = json!({"width_nm":100_000,"length_nm":200_000,"rotation_mdeg":0});
    mixed["non_plated_holes"] = json!([{"center":{"x_nm":0,"y_nm":2_000_000},"diameter_nm":500_000}]);
    roundtrip(&mixed)?;

    let mut oriented = mixed.clone();
    oriented["format"] = json!("pcbcraft-footprint/7");
    oriented["orientation"] = json!({"polarized":true,"pin_1":"1","zero":"ipc-7351"});
    roundtrip(&oriented)?;
    for mut historical in [mixed, oriented.clone()] {
        historical["pads"][0]["core_contact"] = json!(true);
        assert!(read(&historical).err().is_some_and(|error| error.contains("metal-base pad contacts")));
    }

    oriented["format"] = json!("pcbcraft-footprint/22");
    roundtrip(&oriented)?;
    let mut without_contact_v27 = oriented.clone();
    without_contact_v27["format"] = json!("pcbcraft-footprint/27");
    assert!(read(&without_contact_v27).err().is_some_and(|error| error.contains("requires a pad with metal-base core contact")));
    oriented["pads"][0]["core_contact"] = json!(true);
    assert!(read(&oriented).err().is_some_and(|error| error.contains("metal-base pad contacts")));
    oriented["format"] = json!("pcbcraft-footprint/27");
    roundtrip(&oriented)?;
    for (value, diagnostic) in [(json!(false), "core_contact must be true or omitted"), (Value::Null, "expected a boolean")] {
        oriented["pads"][0]["core_contact"] = value;
        assert!(read(&oriented).err().is_some_and(|error| error.contains(diagnostic)));
    }
    Ok(())
}

/// Core contact belongs to the pinned footprint definition, never to a board-local pad override.
/// Both the edit command and native board decoding reject overrides that toggle `core_contact`,
/// while geometry overrides that preserve the definition's contact keep view and DRC in sync.
#[test]
fn pad_overrides_cannot_toggle_core_contact() -> Result<(), Box<dyn std::error::Error>> {
    use crate::board::padstack::SET_PAD_PROPERTIES;
    use crate::persistence::test_board_path;

    // On a metal-base board, pad 1 has core_contact = true and pad 2 has core_contact = false.
    let mut metal = fixture("VOUT", true)?;
    let fp = view(&metal).footprints().next().ok_or("missing footprint")?.id;

    let mut clear_contact = view(&metal).pad_properties(&fp, "1").ok_or("missing pad 1")?.default.clone();
    assert!(clear_contact.core_contact);
    clear_contact.core_contact = false;
    let err = metal
        .apply(SET_PAD_PROPERTIES, &json!({"footprint":fp,"pad":"1","properties":clear_contact,"expected_revision":metal.revision()}))
        .unwrap_err();
    assert!(err.to_string().contains("Edit metal-base core contact in the footprint definition"), "{err}");

    let mut add_contact = view(&metal).pad_properties(&fp, "2").ok_or("missing pad 2")?.default.clone();
    assert!(!add_contact.core_contact);
    add_contact.core_contact = true;
    let err = metal
        .apply(SET_PAD_PROPERTIES, &json!({"footprint":fp,"pad":"2","properties":add_contact,"expected_revision":metal.revision()}))
        .unwrap_err();
    assert!(err.to_string().contains("Edit metal-base core contact in the footprint definition"), "{err}");

    // Preserving core_contact = true while resizing pad 1 succeeds and keeps view + DRC aligned.
    let mut widened = view(&metal).pad_properties(&fp, "1").ok_or("missing pad 1")?.default.clone();
    widened.width_nm += 100_000;
    metal.apply(SET_PAD_PROPERTIES, &json!({"footprint":fp,"pad":"1","properties":widened,"expected_revision":metal.revision()}))?;
    assert_eq!(findings(&mut metal)?.len(), 1);
    assert_eq!(view(&metal).core_connected_nets().len(), 2);
    let saved_metal = encode_documents(metal.snapshot().ok_or("snapshot missing")?)?;
    assert_eq!(encode_documents(decode_documents(&saved_metal)?)?, saved_metal);

    // Tampering with board.json to clear core_contact in that override is refused on reopen.
    let metal_path = test_board_path(&saved_metal);
    let mut metal_doc: Value = serde_json::from_slice(&saved_metal[&metal_path])?;
    metal_doc["footprints"][0]["pad_overrides"]["1"].as_object_mut().ok_or("override missing")?.remove("core_contact");
    let mut tampered_metal = saved_metal.clone();
    tampered_metal.insert(metal_path, serde_json::to_vec(&metal_doc)?);
    assert!(decode_documents(&tampered_metal).unwrap_err().contains("invalid board override for pad 1"));

    // On a rigid board (pcbcraft-board/60), neither the command nor board.json may inject core_contact = true.
    let mut rigid = fixture("VOUT", false)?;
    let rigid_fp = view(&rigid).footprints().next().ok_or("missing footprint")?.id;
    let mut rigid_add = view(&rigid).pad_properties(&rigid_fp, "2").ok_or("missing pad 2")?.default.clone();
    rigid_add.core_contact = true;
    let err = rigid
        .apply(SET_PAD_PROPERTIES, &json!({"footprint":rigid_fp,"pad":"2","properties":rigid_add,"expected_revision":rigid.revision()}))
        .unwrap_err();
    assert!(err.to_string().contains("Edit metal-base core contact in the footprint definition"), "{err}");

    let mut rigid_wide = view(&rigid).pad_properties(&rigid_fp, "2").ok_or("missing pad 2")?.default.clone();
    rigid_wide.width_nm += 100_000;
    rigid.apply(SET_PAD_PROPERTIES, &json!({"footprint":rigid_fp,"pad":"2","properties":rigid_wide,"expected_revision":rigid.revision()}))?;
    let saved_rigid = encode_documents(rigid.snapshot().ok_or("snapshot missing")?)?;
    let rigid_path = test_board_path(&saved_rigid);
    let mut rigid_doc: Value = serde_json::from_slice(&saved_rigid[&rigid_path])?;
    assert_eq!(rigid_doc["format"], "pcbcraft-board/60");
    rigid_doc["footprints"][0]["pad_overrides"]["2"]["core_contact"] = json!(true);
    let mut tampered_rigid = saved_rigid.clone();
    tampered_rigid.insert(rigid_path, serde_json::to_vec(&rigid_doc)?);
    assert!(decode_documents(&tampered_rigid).unwrap_err().contains("invalid board override for pad 2"));
    Ok(())
}

/// A valid component-side core-contact pad whose padstack omits mounting copper while carrying
/// a mask opening yields zero copper lands, yet inspection, sync DRC, and resumable DRC all
/// retain it—both when authored on a landless board and when applied via `pcb.set_pad_properties`.
#[test]
fn core_contact_without_mounting_copper_matches_inspection_and_drc() -> Result<(), Box<dyn std::error::Error>> {
    use crate::board::padstack::{CopperOverride, CopperSelector, LandGeometry, LayerFeature, OffsetLand, PadStack, SET_PAD_PROPERTIES};

    let omitted_stack = |pad: &crate::board::definition::RectPad| {
        Box::new(PadStack {
            copper: vec![CopperOverride { layer: CopperSelector::Mounting, feature: LayerFeature::Omitted }],
            mounting_mask: Some(LayerFeature::Shape {
                land: OffsetLand {
                    geometry: LandGeometry {
                        width_nm: pad.width_nm,
                        height_nm: pad.height_nm,
                        rotation: pad.rotation,
                        shape: pad.shape.clone(),
                        corner_radius_nm: pad.corner_radius_nm,
                    },
                    offset: Point { x_nm: 0, y_nm: 0 },
                },
            }),
            ..PadStack::default()
        })
    };

    // Authored footprint where every pad omits mounting copper, leaving the board with zero copper lands.
    let mut editor = editor()?;
    let item = editor.snapshot();
    for (&object, primitive) in &item.objects {
        if let crate::authoring::Primitive::Pad { pad } = primitive {
            let mut pad = pad.clone();
            pad.core_contact = pad.number == "1";
            pad.pad_stack = Some(omitted_stack(&pad));
            editor.execute(editor.revision(), crate::authoring::Action::Replace { object, primitive: crate::authoring::Primitive::Pad { pad } })?;
        }
    }
    let mut source = editor.snapshot().export_native()?;
    source["library"] = json!("core-omitted");
    let manifest = json!({"format":"pcbcraft-library/1","id":"core-omitted","name":"Core omitted","license":source["license"]});
    let mut landless = Session::default();
    landless.apply("project.new", &json!({"create_board":true}))?;
    landless.execute(
        crate::library::sources::LOAD,
        &json!({"source":"core-omitted","documents":{
            "library.json":manifest.to_string(),"footprints/resistor-0402.json":source.to_string()
        }}),
    )?;
    landless.apply(INITIALIZE_BOARD_SETUP, &json!({"copper_layers":2,"expected_revision":landless.revision()}))?;
    let metal = aluminium(&landless);
    landless.apply(SET_BOARD_SETUP, &json!({"setup":metal,"expected_revision":landless.revision()}))?;
    for (name, x) in [("GND", 0), ("VOUT", 20_000_000)] {
        landless.apply(PLACE_RESISTOR, &json!({"x_nm":x,"y_nm":0,"expected_revision":landless.revision()}))?;
        let project = landless.project().ok_or("project missing")?;
        let symbol = project.symbols().last().ok_or("symbol missing")?;
        let component = format!("component-{}", symbol.component);
        let at = project.terminal_position(symbol.terminals()[0]).ok_or("terminal missing")?;
        landless.apply(
            crate::net_labels::ADD,
            &json!({"name":name,"style":"global","x_nm":at.x_nm,"y_nm":at.y_nm,"expected_revision":landless.revision()}),
        )?;
        landless.apply(
            ASSIGN_FOOTPRINT,
            &json!({"component":component,"library":"core-omitted","definition":"resistor-0402",
                "definition_revision":source["revision"],"mapping":{"1":"1","2":"2"},"expected_revision":landless.revision()}),
        )?;
        landless.apply(PLACE_ASSIGNED_FOOTPRINT, &json!({"component":component,"x_nm":x,"y_nm":0,"expected_revision":landless.revision()}))?;
    }
    let expected_items = |session: &Session| -> Vec<String> {
        view(session).footprints().map(|fp| format!("{}:1", fp.id)).collect::<BTreeSet<_>>().into_iter().collect()
    };
    assert!(crate::board::track::lands(view(&landless)).is_empty(), "all pads omit mounting copper");
    let nets = view(&landless).core_connected_nets();
    assert_eq!(nets.iter().map(|net| net.name.as_str()).collect::<BTreeSet<_>>(), BTreeSet::from(["GND", "VOUT"]));
    let sync = findings(&mut landless)?;
    assert_eq!(sync.len(), 1);
    assert_eq!(sync[0]["items"], json!(expected_items(&landless)));
    assert_eq!(sync[0]["nets"], serde_json::to_value(&nets)?);
    assert_eq!(resumable_findings(&landless)?, sync);

    // Board-local `pcb.set_pad_properties` omitting mounting copper on a marked pad preserves parity.
    let mut overridden = fixture("VOUT", true)?;
    let fp = view(&overridden).footprints().next().ok_or("missing footprint")?.id;
    let mut props = view(&overridden).pad_properties(&fp, "1").ok_or("missing pad 1")?.default.clone();
    props.pad_stack = Some(omitted_stack(&props));
    overridden.apply(SET_PAD_PROPERTIES, &json!({"footprint":fp,"pad":"1","properties":props,"expected_revision":overridden.revision()}))?;
    assert_eq!(crate::board::track::lands(view(&overridden)).len(), 3, "overridden pad 1 emits no copper land");
    let override_nets = view(&overridden).core_connected_nets();
    let override_sync = findings(&mut overridden)?;
    assert_eq!(override_sync.len(), 1);
    assert_eq!(override_sync[0]["items"], json!(expected_items(&overridden)));
    assert_eq!(override_sync[0]["nets"], serde_json::to_value(&override_nets)?);
    assert_eq!(resumable_findings(&overridden)?, override_sync);
    Ok(())
}

/// Core shorts cannot be waived, and expanding three unchanged marked pads from A,A,B to A,C,B
/// keeps the expanded metal-base short active in both synchronous and resumable DRC.
#[test]
fn core_short_cannot_be_waived_and_stays_active_when_net_membership_expands() -> Result<(), Box<dyn std::error::Error>> {
    use crate::board::drc::waivers::WAIVE_FINDING;
    use crate::persistence::test_board_path;

    let mut s = Session::default();
    s.apply("project.new", &json!({"create_board":true}))?;
    let mut ed = editor()?;
    mark(&mut ed, true)?;
    let mut source = ed.snapshot().export_native()?;
    source["library"] = json!("core-test");
    let manifest = json!({"format":"pcbcraft-library/1","id":"core-test","name":"Core test","license":source["license"]});
    s.execute(
        crate::library::sources::LOAD,
        &json!({"source":"core-test","documents":{
            "library.json":manifest.to_string(),"footprints/resistor-0402.json":source.to_string()
        }}),
    )?;
    s.apply(INITIALIZE_BOARD_SETUP, &json!({"copper_layers":2,"expected_revision":s.revision()}))?;
    let metal = aluminium(&s);
    s.apply(SET_BOARD_SETUP, &json!({"setup":metal,"expected_revision":s.revision()}))?;
    let mut second_label_id = None;
    let mut second_label_at = None;
    for (index, (name, x)) in [("A", 0), ("A", 20_000_000), ("B", 40_000_000)].into_iter().enumerate() {
        s.apply(PLACE_RESISTOR, &json!({"x_nm":x,"y_nm":0,"expected_revision":s.revision()}))?;
        let project = s.project().ok_or("project missing")?;
        let symbol = project.symbols().last().ok_or("symbol missing")?;
        let component = format!("component-{}", symbol.component);
        let at = project.terminal_position(symbol.terminals()[0]).ok_or("terminal missing")?;
        s.apply(crate::net_labels::ADD, &json!({"name":name,"style":"global","x_nm":at.x_nm,"y_nm":at.y_nm,"expected_revision":s.revision()}))?;
        if index == 1 {
            let label = s.project().ok_or("project missing")?.net_labels().last().ok_or("second label missing")?;
            second_label_id = Some(label.object_id());
            second_label_at = Some(label.at);
        }
        s.apply(
            ASSIGN_FOOTPRINT,
            &json!({"component":component,"library":"core-test","definition":"resistor-0402",
                "definition_revision":source["revision"],"mapping":{"1":"1","2":"2"},"expected_revision":s.revision()}),
        )?;
        s.apply(PLACE_ASSIGNED_FOOTPRINT, &json!({"component":component,"x_nm":x,"y_nm":0,"expected_revision":s.revision()}))?;
    }

    assert!(!Kind::CoreShort.can_be_waived());
    let before = findings(&mut s)?;
    assert_eq!(before.len(), 1);
    let items_before = before[0]["items"].clone();
    assert_eq!(items_before.as_array().map(Vec::len), Some(3));
    assert_eq!(resumable_findings(&s)?, before);

    // Attempting to waive the A,A,B core short through the command is refused.
    let board = view(&s).target.board;
    let err =
        s.apply(WAIVE_FINDING, &json!({"board":board,"finding":before[0],"reason":"Accept A and B","expected_revision":s.revision()})).unwrap_err();
    assert!(matches!(err, crate::CommandError::InvalidParams(_)), "{err:?}");
    assert!(s.project().ok_or("project missing")?.board.waivers.is_empty());

    // A tampered saved board carrying a core_short waiver is also refused on decode.
    let saved = encode_documents(s.snapshot().ok_or("missing snapshot")?)?;
    let board_path = test_board_path(&saved);
    let mut doc: Value = serde_json::from_slice(&saved[&board_path])?;
    doc["waivers"] = json!([{
        "id": uuid::Uuid::from_u128(99),
        "kind": "core_short",
        "items": items_before,
        "at": before[0]["at"],
        "reason": "Tampered"
    }]);
    let mut tampered = saved.clone();
    tampered.insert(board_path, serde_json::to_vec(&doc)?);
    assert!(decode_documents(&tampered).unwrap_err().contains("this finding cannot be waived"));

    // Transition the unchanged second marked pad from A to C (A,A,B -> A,C,B).
    let label_id = second_label_id.ok_or("missing second label id")?;
    let label_at = second_label_at.ok_or("missing second label position")?;
    s.apply(
        crate::net_labels::SET,
        &json!({"id":label_id,"name":"C","style":"global","x_nm":label_at.x_nm,"y_nm":label_at.y_nm,"expected_revision":s.revision()}),
    )?;

    // Both synchronous and resumable DRC keep the expanded A,B,C short active on the same pads.
    let sync_report = s.execute(CHECK_DESIGN, &json!({}))?;
    assert_eq!(sync_report["design_check"]["counts"]["core_short"], json!(1));
    assert!(sync_report["design_check"].get("waived").is_none());
    let after = findings(&mut s)?;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["items"], items_before);
    let net_names = after[0]["nets"].as_array().ok_or("missing nets")?.iter().filter_map(|net| net["name"].as_str()).collect::<BTreeSet<_>>();
    assert_eq!(net_names, BTreeSet::from(["A", "B", "C"]));
    let resumable_after = resumable_findings(&s)?;
    assert_eq!(resumable_after, after);
    Ok(())
}
